//! The desktop wrapper draws native controls over the same hit targets the TUI rendered.
use crate::{app::App, keys::Action};
use serde::{Deserialize, Serialize};
use std::{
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
}

#[derive(Clone, Copy, Hash, Serialize)]
struct Overflow {
    count: usize,
    x: u16,
}

#[derive(Serialize)]
struct Presentation<'a> {
    modal: bool,
    finding: bool,
    native_keys: bool,
    strip_rows: u16,
    compact: bool,
    before: Option<Overflow>,
    after: Option<Overflow>,
    palette: Option<Palette<'a>>,
    tabs: Vec<Tab<'a>>,
    actions: Actions,
}

fn actions(app: &App) -> Actions {
    let mut result = Actions::default();
    for (hit, action) in &app.chrome_hits {
        let center = Some([hit.x + hit.width / 2, hit.y]);
        match action {
            Action::Palette => result.palette = center,
            Action::NewTab => result.new_tab = center,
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
        let modal = app.modal.is_some()
            || app.alert.is_some()
            || !app.interaction_visible
            || app.native_keys;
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
                (strip && left == before).then_some(Overflow {
                    count,
                    x: hit.area.x + hit.area.width / 2,
                })
            })
        };
        let (before, after) = (overflow(true), overflow(false));
        let tabs = app.tab_hits.iter().filter_map(|hit| {
            if !strip || hit.area.width == 0 || hit.overflow.is_some() {
                return None;
            }
            let project = hit
                .project
                .map_or(Some(&app.project), |slot| app.saved_projects.get(slot))?;
            let work = project.workspaces.get(hit.workspace)?;
            let view = app.tab_views.get(hit.view)?;
            let title = if hit.abbreviated {
                view.suffix().unwrap_or(view.label())
            } else if hit.compact
                && view.title_width > usize::from(hit.area.width.saturating_sub(3))
            {
                view.label()
            } else {
                &view.title
            };
            Some(Tab {
                title,
                full_title: &view.title,
                suffix: view
                    .suffix_start
                    .filter(|_| title == view.title)
                    .map(|start| &view.title[start..]),
                detail: work.tree.path.to_str().unwrap_or_else(|| work.label()),
                active: hit.active,
                indicator: crate::ui::tab_indicator(work, view),
                x: hit.area.x,
                width: hit.area.width,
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
            finding,
            app.native_keys,
            strip_rows,
            compact,
            before,
            after,
            &actions,
        )
            .hash(&mut hash);
        // matches are a pure function of the query and the fixed command inventory.
        palette
            .map(|p| (p.request, p.revision, &p.query, p.selected))
            .hash(&mut hash);
        for tab in tabs.clone() {
            tab.hash(&mut hash);
        }
        let key = hash.finish();
        if self.last_sent == Some(key) {
            return true;
        }
        let frame = Presentation {
            modal,
            finding,
            native_keys: app.native_keys,
            strip_rows,
            compact,
            before,
            after,
            palette: palette.map(|p| Palette {
                request: p.request,
                revision: p.revision,
                query: &p.query,
                selected: p.selected,
                matches: p.matches.iter().map(|(label, _)| *label).collect(),
            }),
            tabs: tabs.collect(),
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
            Err(error) => error.kind() != std::io::ErrorKind::WouldBlock,
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Read);
    }
}
