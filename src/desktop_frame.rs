//! The desktop wrapper draws native controls over the same hit targets the TUI rendered.
use crate::{
    app::{App, TabHit, Workspace, WorkspaceView},
    keys::Action,
    link::{DeviceId, JobId},
};
use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    env,
    hash::{DefaultHasher, Hash, Hasher},
    os::{
        fd::{FromRawFd, RawFd},
        unix::net::UnixDatagram,
    },
};

/// Commands from the launcher's private paired socket. Each request belongs to
/// one open palette and can only operate on Crit's currently available matches.
#[derive(Deserialize)]
pub struct PaletteInput {
    pub request: u64,
    #[serde(flatten)]
    pub action: PaletteAction,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PaletteAction {
    Open,
    Toolbar {
        target: ToolbarTarget<'static>,
    },
    Edit {
        revision: u64,
        query: String,
    },
    Next,
    Previous,
    First,
    Last,
    Activate {
        query: String,
        label: Option<String>,
    },
    Cancel,
    Ask,
    NativeKeys,
    ExitNativeKeys,
}

/// Identities outlive a redraw. A GTK click can arrive after the same cells
/// have been assigned to a different tab or a different device's job.
#[derive(Deserialize, Hash, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolbarTarget<'a> {
    Tab {
        workspace: u64,
        session: Option<u64>,
    },
    Chat {
        device: Option<Cow<'a, DeviceId>>,
        job: Cow<'a, JobId>,
    },
    Filter,
    MoreChats {
        filtered: bool,
        device: Option<Cow<'a, DeviceId>>,
    },
    NewTab {
        workspace: u64,
    },
}

fn tab_view<'a>(app: &'a App, hit: &TabHit) -> Option<(&'a Workspace, &'a WorkspaceView)> {
    let project = hit
        .project
        .map_or(Some(&app.project), |slot| app.saved_projects.get(slot))?;
    Some((
        project.workspaces.get(hit.workspace)?,
        app.tab_views.get(hit.view)?,
    ))
}

fn tab_target(work: &Workspace, view: &WorkspaceView) -> Option<ToolbarTarget<'static>> {
    let session = match view.session {
        Some(slot) => Some(work.sessions.get(slot)?.id),
        None => None,
    };
    Some(ToolbarTarget::Tab {
        workspace: work.instance,
        session,
    })
}

fn chat_target(app: &App, index: Option<usize>) -> Option<ToolbarTarget<'_>> {
    if let Some(index) = index {
        let (device, job) = app.chat_strip.chips.get(index)?.identity();
        Some(ToolbarTarget::Chat {
            device: device.map(Cow::Borrowed),
            job: Cow::Borrowed(job),
        })
    } else {
        Some(ToolbarTarget::MoreChats {
            filtered: app.chat_strip.is_filtered(),
            device: app.chat_strip.filtered_peer().map(Cow::Borrowed),
        })
    }
}

/// Resolve a native click against the current, visible hit map before sending
/// it through the same mouse handler as a TUI click.
pub(crate) fn toolbar_hit(app: &App, target: &ToolbarTarget<'_>) -> Option<Rect> {
    if app.panes.iter().map(|pane| pane.area.y).min().unwrap_or(0) == 0 {
        return None;
    }
    match target {
        ToolbarTarget::Tab { .. } => app.tab_hits.iter().find_map(|hit| {
            let (work, view) = tab_view(app, hit)?;
            (tab_target(work, view)?.eq(target)).then_some(hit.area)
        }),
        ToolbarTarget::Chat { .. } | ToolbarTarget::MoreChats { .. } => app
            .chat_strip
            .hits
            .iter()
            .find_map(|(area, index)| (chat_target(app, *index)?.eq(target)).then_some(*area)),
        ToolbarTarget::Filter => app.chat_strip.filter_hit,
        ToolbarTarget::NewTab { workspace } if *workspace == app.focused().instance => app
            .chrome_hits
            .iter()
            .find_map(|(area, action)| (*action == Action::NewTab).then_some(*area)),
        ToolbarTarget::NewTab { .. } => None,
    }
}

#[derive(Serialize, Hash)]
struct Palette<'a> {
    request: u64,
    revision: u64,
    query: &'a str,
    selected: usize,
    matches: Vec<&'static str>,
}

pub struct Publisher {
    socket: UnixDatagram,
    last_sent: Option<u64>,
    buffer: Vec<u8>,
}

#[derive(Serialize, Hash)]
struct Tab<'a> {
    target: ToolbarTarget<'a>,
    title: &'a str,
    full_title: &'a str,
    suffix: Option<&'a str>,
    active: bool,
    detail: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    indicator: Option<crate::ui::TabIndicator>,
    x: u16,
    width: u16,
}

#[derive(Default, Hash, Serialize)]
struct Actions {
    #[serde(skip_serializing_if = "Option::is_none")]
    palette: Option<[u16; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_tab: Option<[u16; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_tab_target: Option<ToolbarTarget<'static>>,
}

#[derive(Hash, Serialize)]
struct Overflow<'a> {
    count: usize,
    x: u16,
    target: ToolbarTarget<'a>,
}

#[derive(Hash, Serialize)]
struct ChatFilter<'a> {
    label: &'a str,
    hit: [u16; 2],
    filtered: bool,
    empty: bool,
}

#[derive(Serialize)]
struct Presentation<'a> {
    modal: bool,
    toolbar_enabled: bool,
    finding: bool,
    native_keys: bool,
    strip_rows: u16,
    compact: bool,
    before: Option<Overflow<'a>>,
    after: Option<Overflow<'a>>,
    chat_filter: Option<ChatFilter<'a>>,
    chat_overflow: Option<Overflow<'a>>,
    palette: Option<Palette<'a>>,
    tabs: Vec<Tab<'a>>,
    chats: Vec<Tab<'a>>,
    actions: Actions,
}

fn actions(app: &App) -> Actions {
    let mut result = Actions::default();
    for (hit, action) in &app.chrome_hits {
        let center = Some([hit.x + hit.width / 2, hit.y]);
        match action {
            Action::Palette => result.palette = center,
            Action::NewTab => {
                result.new_tab = center;
                result.new_tab_target = Some(ToolbarTarget::NewTab {
                    workspace: app.focused().instance,
                });
            }
            _ => {}
        }
    }
    result
}

#[cfg(target_os = "linux")]
fn unix_socket(fd: RawFd) -> bool {
    let mut domain = 0_i32;
    let mut len = std::mem::size_of_val(&domain) as libc::socklen_t;
    let status = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_DOMAIN,
            (&raw mut domain).cast(),
            &mut len,
        )
    };
    status == 0 && domain == libc::AF_UNIX
}

#[cfg(any(not(target_os = "linux"), test))]
fn socket_name_is_unix(fd: RawFd) -> bool {
    let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&address) as libc::socklen_t;
    let status = unsafe { libc::getsockname(fd, (&raw mut address).cast(), &mut len) };
    status == 0 && i32::from(address.ss_family) == libc::AF_UNIX
}

#[cfg(not(target_os = "linux"))]
use socket_name_is_unix as unix_socket;

#[cfg(test)]
#[test]
fn portable_socket_domain_distinguishes_unix_from_inet() {
    use std::os::fd::AsRawFd;
    let (unix, _) = UnixDatagram::pair().unwrap();
    let inet = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    assert!(socket_name_is_unix(unix.as_raw_fd()));
    assert!(!socket_name_is_unix(inet.as_raw_fd()));
}

#[test]
fn native_chat_controls_use_the_drawn_hits_and_report_hidden_jobs() {
    use crate::{link::JobState, overview::remote::RemoteJob};
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::{Value, json};

    let mut app = crate::app::strip_test_app();
    for (i, (owner, description, work)) in [
        ("Workbox", "Review", true),
        ("Workbox", "Ship", true),
        ("Studio", "Review", false),
        ("Server", "Review", false),
        ("Office", "Review", false),
    ]
    .into_iter()
    .enumerate()
    {
        let device = if i == 1 { 1 } else { i + 1 };
        app.remote_jobs.push(RemoteJob {
            device: format!("{device:032x}").parse().unwrap(),
            id: format!("{:032x}", i + 100),
            owner: owner.into(),
            reachable: true,
            state: JobState::Waiting,
            work,
            description: Some(description.into()),
        });
    }
    let peers: Vec<_> = app
        .remote_jobs
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 1)
        .map(|(_, job)| crate::link::PeerView {
            device: job.device.clone(),
            label: job.owner.clone(),
            work: job.work,
            work_trusted: false,
            reachable: true,
            jobs: Vec::new(),
        })
        .collect();
    app.chat_strip.set_peers(&peers);
    let (socket, receiver) = UnixDatagram::pair().unwrap();
    // Match the launcher's frame buffers; Darwin defaults to 2 KiB per datagram.
    rustix::net::sockopt::set_socket_send_buffer_size(&socket, 262144).unwrap();
    rustix::net::sockopt::set_socket_recv_buffer_size(&receiver, 262144).unwrap();
    receiver.set_nonblocking(true).unwrap();
    let mut publisher = Publisher {
        socket,
        last_sent: None,
        buffer: Vec::new(),
    };
    let mut bytes = [0; 8192];
    for width in [160, 36] {
        let mut terminal = Terminal::new(TestBackend::new(width, 15)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw_window(frame, &mut app, true);
            })
            .unwrap();
        assert!(publisher.draw(&app));
        let n = receiver.recv(&mut bytes).unwrap();
        let frame: Value = serde_json::from_slice(&bytes[..n]).unwrap();
        let area = app.chat_strip.filter_hit.unwrap();
        assert_eq!(
            frame["chat_filter"],
            json!({"label": "All", "hit": [area.x + area.width / 2, area.y], "filtered": false, "empty": false})
        );
        let chats = frame["chats"].as_array().unwrap();
        if width == 160 {
            assert_eq!(chats.len(), 5);
            assert_eq!(chats[0]["title"], "Workbox [Work]: Review");
            assert_eq!(chats[1]["title"], "Ship");
            assert_eq!(chats[1]["full_title"], "Workbox [Work]: Ship");
            assert_eq!(chats[0]["indicator"]["state"], "blocked");
            assert!(frame["chat_overflow"].is_null());
            let input: PaletteInput = serde_json::from_value(json!({
                "op": "toolbar", "request": 0, "target": chats[0]["target"]
            }))
            .unwrap();
            let PaletteAction::Toolbar { target } = input.action else {
                unreachable!()
            };
            assert_eq!(toolbar_hit(&app, &target), Some(app.chat_strip.hits[0].0));
            // A queued click follows the same peer and job after a reorder. A
            // replacement with the same caption cannot receive the old click.
            app.chat_strip.chips.swap(0, 1);
            assert_eq!(toolbar_hit(&app, &target), Some(app.chat_strip.hits[1].0));
            let removed = app.chat_strip.chips.remove(1);
            assert!(toolbar_hit(&app, &target).is_none());
            app.chat_strip.chips.insert(1, removed);
            app.chat_strip.chips.swap(0, 1);
        } else {
            let (area, target) = app.chat_strip.hits.last().unwrap();
            assert!(target.is_none());
            assert_eq!(
                frame["chat_overflow"],
                json!({"count": 5 - chats.len(), "x": area.x + area.width / 2,
                    "target": {"kind": "more_chats", "filtered": false, "device": null}})
            );
        }
        for (tab, (area, _)) in chats.iter().zip(&app.chat_strip.hits) {
            assert_eq!(tab["x"], area.x);
            assert_eq!(tab["width"], area.width);
        }
    }
    app.native_keys = true;
    assert!(publisher.draw(&app));
    let n = receiver.recv(&mut bytes).unwrap();
    let frame: Value = serde_json::from_slice(&bytes[..n]).unwrap();
    assert_eq!(frame["modal"], true);
    assert_eq!(frame["toolbar_enabled"], true);
    app.open_chat_filter();
    assert!(publisher.draw(&app));
    let n = receiver.recv(&mut bytes).unwrap();
    let frame: Value = serde_json::from_slice(&bytes[..n]).unwrap();
    assert_eq!(frame["toolbar_enabled"], false);
}

impl Publisher {
    /// Called once, before the terminal and worker threads start. Pane children never inherit
    /// the launcher's descriptor or its environment marker.
    pub fn take() -> Option<Self> {
        let raw = env::var_os("CRIT_DESKTOP_FD")?;
        unsafe { env::remove_var("CRIT_DESKTOP_FD") };
        let fd: RawFd = raw.to_str()?.parse().ok()?;
        if fd < 3 {
            return None;
        }
        let mut ty = 0_i32;
        let mut len = std::mem::size_of_val(&ty) as libc::socklen_t;
        let status = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&raw mut ty).cast(),
                &mut len,
            )
        };
        if status != 0 || ty != libc::SOCK_DGRAM {
            return None;
        }
        if !unix_socket(fd) {
            return None;
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return None;
        }
        // The desktop launcher transfers sole ownership of this connected datagram socket.
        let socket = unsafe { UnixDatagram::from_raw_fd(fd) };
        socket.peer_addr().ok()?;
        socket.set_nonblocking(true).ok()?;
        Some(Self {
            socket,
            last_sent: None,
            buffer: Vec::new(),
        })
    }

    pub fn start_input(
        &self,
        tx: std::sync::mpsc::SyncSender<crate::event::Event>,
    ) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        let socket = self.socket.try_clone()?;
        std::thread::Builder::new()
            .name("desktop-controls".into())
            .spawn(move || {
                let mut buffer = [0; 4097];
                let mut poll = libc::pollfd {
                    fd: socket.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                loop {
                    if unsafe { libc::poll(&mut poll, 1, -1) } < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    match socket.recv(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) if n < buffer.len() => {
                            if let Ok(input) = serde_json::from_slice(&buffer[..n])
                                && tx.send(crate::event::Event::DesktopPalette(input)).is_err()
                            {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                        Err(_) => break,
                    }
                }
            })?;
        Ok(())
    }

    /// Return false only when the socket was full and needs another draw to retry.
    pub fn draw(&mut self, app: &App) -> bool {
        let toolbar_enabled = app.modal.is_none() && app.alert.is_none() && app.interaction_visible;
        let modal = !toolbar_enabled || app.native_keys;
        let finding = matches!(app.modal, Some(crate::app::Modal::Find(_)))
            && app.alert.is_none()
            && app.interaction_visible
            && !app.native_keys;
        // The GTK toolbar replaces every terminal row above the visible panes.
        let strip_rows = app.panes.iter().map(|pane| pane.area.y).min().unwrap_or(0);
        let strip = strip_rows > 0;
        let palette = match &app.modal {
            Some(crate::app::Modal::Commands(palette))
                if strip && app.alert.is_none() && !app.native_keys =>
            {
                Some(palette)
            }
            _ => None,
        };
        let compact = app.tab_hits.first().is_some_and(|hit| hit.compact);
        let overflow = |before| {
            app.tab_hits.iter().find_map(|hit| {
                let (left, count) = hit.overflow?;
                let (work, view) = tab_view(app, hit)?;
                (strip && left == before).then_some(Overflow {
                    count,
                    x: hit.area.x + hit.area.width / 2,
                    target: tab_target(work, view)?,
                })
            })
        };
        let (before, after) = (overflow(true), overflow(false));
        let filtered = app.chat_strip.is_filtered();
        let chat_filter = app
            .chat_strip
            .filter_hit
            .filter(|_| strip)
            .zip(app.chat_strip.filter_label())
            .map(|(area, label)| ChatFilter {
                label,
                hit: [area.x + area.width / 2, area.y],
                filtered,
                empty: filtered && app.chat_strip.chips.is_empty(),
            });
        let active_chat = if filtered {
            app.focused_session().map(|session| session.id)
        } else {
            None
        };
        let tabs = app.tab_hits.iter().filter_map(|hit| {
            if !strip || hit.area.width == 0 || hit.overflow.is_some() {
                return None;
            }
            let (work, view) = tab_view(app, hit)?;
            let title = if hit.abbreviated {
                view.suffix().unwrap_or(view.label())
            } else if hit.compact
                && view.title_width > usize::from(hit.area.width.saturating_sub(3))
            {
                view.label()
            } else {
                view.caption()
            };
            Some(Tab {
                target: tab_target(work, view)?,
                title,
                full_title: &view.title,
                suffix: view
                    .suffix_start
                    .filter(|_| title == view.title)
                    .map(|start| &view.title[start..]),
                detail: work.tree.path.to_str().unwrap_or_else(|| work.label()),
                active: hit.active,
                indicator: crate::ui::tab_indicator(work, view, &app.chat_strip),
                x: hit.area.x,
                width: hit.area.width,
            })
        });
        let mut chat_hits = app
            .chat_strip
            .hits
            .iter()
            .filter(|(area, _)| strip && area.width > 0);
        let chats = chat_hits.clone().filter_map(|(area, index)| {
            use crate::{link::JobState, ui::TabIndicator};
            let chip = &app.chat_strip.chips[(*index)?];
            let (detail, indicator) = match chip.state {
                JobState::Running => ("Running", Some(TabIndicator::Working)),
                JobState::Waiting => ("Waiting", Some(TabIndicator::Blocked)),
                JobState::Idle => ("Idle", None),
                JobState::Stopped => ("Stopped", None),
            };
            Some(Tab {
                target: chat_target(app, *index)?,
                title: chip.label(),
                full_title: &chip.title,
                suffix: None,
                active: chip.session.is_some() && chip.session == active_chat,
                detail,
                indicator,
                x: area.x,
                width: area.width,
            })
        });
        let chat_overflow = chat_hits
            .find_map(|(area, index)| index.is_none().then_some(area))
            .and_then(|area| {
                Some(Overflow {
                    count: app.chat_strip.chips.len() - chats.clone().count(),
                    x: area.x + area.width / 2,
                    target: chat_target(app, None)?,
                })
            });
        let actions = if !strip {
            Actions::default()
        } else {
            actions(app)
        };
        // Terminal output and spinner ticks usually have no effect on native controls.
        // Fingerprint the borrowed model before allocating collections or serializing.
        let mut hash = DefaultHasher::new();
        (
            modal,
            toolbar_enabled,
            finding,
            app.native_keys,
            strip_rows,
            compact,
            &before,
            &after,
            &chat_filter,
            &chat_overflow,
            &actions,
        )
            .hash(&mut hash);
        // matches are a pure function of the query and the fixed command inventory.
        palette
            .map(|p| (p.request, p.revision, &p.query, p.selected))
            .hash(&mut hash);
        for (section, tab) in tabs
            .clone()
            .map(|tab| (false, tab))
            .chain(chats.clone().map(|tab| (true, tab)))
        {
            section.hash(&mut hash);
            tab.hash(&mut hash);
        }
        let key = hash.finish();
        if self.last_sent == Some(key) {
            return true;
        }
        let frame = Presentation {
            modal,
            toolbar_enabled,
            finding,
            native_keys: app.native_keys,
            strip_rows,
            compact,
            before,
            after,
            chat_filter,
            chat_overflow,
            palette: palette.map(|p| Palette {
                request: p.request,
                revision: p.revision,
                query: &p.query,
                selected: p.selected,
                matches: p.matches.iter().map(|(label, _)| *label).collect(),
            }),
            tabs: tabs.collect(),
            chats: chats.collect(),
            actions,
        };
        self.buffer.clear();
        if serde_json::to_writer(&mut self.buffer, &frame).is_err() {
            return true;
        }
        match self.socket.send(&self.buffer) {
            Ok(_) => {
                self.last_sent = Some(key);
                true
            }
            Err(error) => {
                error.kind() != std::io::ErrorKind::WouldBlock
                    && error.raw_os_error() != Some(libc::ENOBUFS)
            }
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Read);
    }
}
