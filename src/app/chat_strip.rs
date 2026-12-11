use super::*;
use crate::link::{DeviceId, JobId, JobState, PeerView};
use crossterm::event::MouseEvent;
use std::{borrow::Cow, fmt::Write as _};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteJob {
    pub device: crate::link::DeviceId,
    pub id: String,
    pub owner: String,
    pub reachable: bool,
    pub state: crate::link::JobState,
    pub work: bool,
    pub description: Option<String>,
}

#[derive(Clone, Default, PartialEq, Eq)]
enum Scope {
    #[default]
    All,
    Local,
    Peer(DeviceId),
}

pub(crate) struct PairedDevice {
    pub id: DeviceId,
    pub label: String,
    pub work: bool,
    pub work_trusted: bool,
    pub reachable: bool,
    pub has_jobs: bool,
}

/// Cached with `tab_views`. All devices supplements the open tabs; a device
/// filter replaces them with its live jobs, including those already open here.
#[derive(Default)]
pub(crate) struct ChatStrip {
    scope: Scope,
    pub(crate) peers: Vec<PairedDevice>,
    /// Closed by the host. Remove these panes between input handling and drawing.
    pub(super) closed_viewers: Vec<u64>,
    pub chips: Vec<ChatChip>,
    /// Frame-owned hit regions: `None` is the overflow button.
    pub hits: Vec<(Rect, Option<usize>)>,
    pub filter_hit: Option<Rect>,
}

#[derive(Clone, PartialEq, Eq)]
struct ChatId {
    device: Option<DeviceId>,
    job: JobId,
}

pub(crate) struct ChatChip {
    key: ChatId,
    work: bool,
    pub session: Option<u64>,
    pub title: String,
    compact: Option<String>,
    name_start: usize,
    label_start: usize,
    pub title_width: usize,
    pub state: JobState,
}

impl ChatChip {
    pub(crate) fn identity(&self) -> (Option<&DeviceId>, &JobId) {
        (self.key.device.as_ref(), &self.key.job)
    }

    pub fn label(&self) -> &str {
        &self.caption()[self.label_start..]
    }

    fn caption(&self) -> &str {
        self.compact.as_deref().unwrap_or(&self.title)
    }
}

/// Job summaries may come from an older
/// publisher. Shorten only Crit's agent/checkout format, not arbitrary paths.
fn job_caption(name: &str) -> (Cow<'_, str>, Option<&str>) {
    let literal = (Cow::Borrowed(name), None);
    let Some((agent, checkout)) = name.split_once(" · ") else {
        return literal;
    };
    if AgentKind::from_kind(agent).is_none() || checkout.is_empty() {
        return literal;
    }
    let caption = match checkout.split_once(" / ") {
        Some(("", _) | (_, "")) => return literal,
        Some((project, "main" | "master" | "terminal")) => Cow::Borrowed(project),
        Some((project, branch)) => Cow::Owned(format!("{project} ({branch})")),
        None => Cow::Borrowed(checkout),
    };
    (caption, Some(agent))
}

fn name_host_chats(chips: &mut [ChatChip], names: &[(Cow<'_, str>, Option<&str>)]) {
    let mut totals = HashMap::new();
    for (name, _) in names {
        *totals.entry(name.as_ref()).or_insert(0) += 1;
    }
    // A project identifies a lone chat. Its agent is more useful when the same
    // project has several chats on this host.
    let preferred: Vec<_> = names
        .iter()
        .map(|(name, agent)| {
            if totals[name.as_ref()] > 1
                && let Some(agent) = agent
            {
                *agent
            } else {
                name.as_ref()
            }
        })
        .collect();
    let mut captions = HashMap::new();
    let mut variants = HashMap::new();
    for ((name, agent), &caption) in names.iter().zip(&preferred) {
        *captions.entry(caption).or_insert(0) += 1;
        variants.entry((name.as_ref(), *agent)).or_insert((0, 0)).0 += 1;
    }
    for ((chip, (name, agent)), preferred) in chips.iter_mut().zip(names).zip(preferred) {
        let (count, seen) = variants.get_mut(&(name.as_ref(), *agent)).unwrap();
        if agent.is_some() || *count > 1 {
            let mut caption = chip.title[..chip.name_start].to_owned();
            if agent.is_some() && totals[name.as_ref()] > 1 && captions[preferred] > *count {
                write!(caption, "{name} · ").unwrap();
            }
            caption.push_str(preferred);
            if *count > 1 {
                *seen += 1;
                write!(caption, " #{seen}").unwrap();
            }
            chip.compact = Some(caption);
        }
        chip.title_width = chip.label().width();
    }
}

impl ChatStrip {
    /// A remote viewer is a local PTY, but its tab belongs to its execution host.
    pub(crate) fn shows_session(&self, pane: &Session) -> bool {
        pane.remote_host.as_ref().is_none_or(|host| {
            self.peers
                .iter()
                .any(|peer| peer.id == host.device && peer.reachable)
        })
    }

    pub(crate) fn filtered_peer(&self) -> Option<&DeviceId> {
        match &self.scope {
            Scope::Peer(device) => Some(device),
            _ => None,
        }
    }

    pub fn is_filtered(&self) -> bool {
        self.scope != Scope::All
    }

    pub(super) fn viewer_label(
        &self,
        device: &DeviceId,
        job: &JobId,
        owner: &str,
        description: &str,
    ) -> String {
        let name = self
            .chips
            .iter()
            .find(|c| c.key.device.as_ref() == Some(device) && c.key.job == *job)
            .map(|c| Cow::Borrowed(&c.caption()[c.name_start..]))
            .unwrap_or_else(|| {
                job_caption(if description.is_empty() {
                    "Chat"
                } else {
                    description
                })
                .0
            });
        format!("{name} @ {owner}")
    }

    pub fn filter_label(&self) -> Option<&str> {
        match &self.scope {
            Scope::All => (!self.peers.is_empty()).then_some("All"),
            Scope::Local => Some(link::local_host_name()),
            Scope::Peer(id) => self
                .peers
                .iter()
                .find(|p| p.id == *id)
                .map(|p| p.label.as_str()),
        }
    }

    /// Keep configured peers even when they publish no jobs. Inventory refreshes
    /// do not change the chosen scope; unpairing that device returns to All.
    pub(crate) fn set_peers(&mut self, peers: &[PeerView]) -> bool {
        if self
            .peers
            .iter()
            .map(|p| {
                (
                    &p.id,
                    &p.label,
                    p.work,
                    p.work_trusted,
                    p.reachable,
                    p.has_jobs,
                )
            })
            .eq(peers.iter().map(|p| {
                (
                    &p.device,
                    &p.label,
                    p.work,
                    p.work_trusted,
                    p.reachable,
                    !p.jobs.is_empty(),
                )
            }))
        {
            return false;
        }
        if let Scope::Peer(id) = &self.scope
            && !peers.iter().any(|p| p.device == *id)
        {
            self.scope = Scope::All;
        }
        self.peers.clear();
        self.peers.extend(peers.iter().map(|p| PairedDevice {
            id: p.device.clone(),
            label: p.label.clone(),
            work: p.work,
            work_trusted: p.work_trusted,
            reachable: p.reachable,
            has_jobs: !p.jobs.is_empty(),
        }));
        true
    }
}

impl PairedDevice {
    pub(crate) fn allows_job(&self, local_work: bool, job_work: bool) -> bool {
        link::allows_job(local_work, self.work, self.work_trusted, job_work)
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Choice {
    Filter(Scope),
    Chat(ChatId),
    Offload(ChatId),
}

pub struct ChatMenuRow {
    pub label: String,
    pub hint: &'static str,
    choice: Choice,
    offload: Option<OffloadDetail>,
}

struct OffloadDetail {
    name_bytes: usize,
    work: bool,
    available: bool,
}

impl ChatMenuRow {
    fn offload(
        key: ChatId,
        name: Option<&str>,
        host: &str,
        work: bool,
        action: std::result::Result<&'static str, &'static str>,
    ) -> Self {
        let name = name.filter(|s| !s.is_empty()).unwrap_or("Chat");
        Self {
            label: format!("{name} · {host}{}", if work { " [Work]" } else { "" }),
            offload: Some(OffloadDetail {
                name_bytes: name.len(),
                work,
                available: action.is_ok(),
            }),
            hint: action.unwrap_or_else(|reason| reason),
            choice: Choice::Offload(key),
        }
    }

    pub(crate) fn unavailable(&self) -> bool {
        self.offload
            .as_ref()
            .is_some_and(|detail| !detail.available)
    }

    pub(crate) fn fit_label(&self, columns: usize) -> Cow<'_, str> {
        let Some(detail) = &self.offload else {
            return Cow::Borrowed(&self.label);
        };
        if self.label.width() <= columns {
            return Cow::Borrowed(&self.label);
        }
        let (name, suffix) = self.label.split_at(detail.name_bytes);
        let class = if detail.work { " [Work]" } else { "" };
        let host = &suffix[" · ".len()..suffix.len() - class.len()];
        let space = columns.saturating_sub(3 + class.len());
        let host_width = host.width().min(space / 2);
        Cow::Owned(format!(
            "{} · {}{class}",
            ui::middle_ellipsis(name, space - host_width),
            ui::middle_ellipsis(host, host_width)
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChatMenuKind {
    Filter,
    Chats,
    Offload,
}

pub struct ChatMenu {
    pub(crate) kind: ChatMenuKind,
    pub title: &'static str,
    pub rows: Vec<ChatMenuRow>,
    pub selected: usize,
    pub bounds: Cell<Rect>,
    pub actions: Cell<ui::picker::Actions>,
    pub list: Cell<Rect>,
    pub first: Cell<usize>,
    pub(crate) visible_rows: std::cell::RefCell<Vec<usize>>,
}

impl ChatMenu {
    pub(crate) fn is_device_filter(&self) -> bool {
        self.kind == ChatMenuKind::Filter
    }

    pub(crate) fn is_offload(&self) -> bool {
        self.kind == ChatMenuKind::Offload
    }

    fn new(
        kind: ChatMenuKind,
        title: &'static str,
        rows: Vec<ChatMenuRow>,
        selected: usize,
    ) -> Self {
        Self {
            kind,
            title,
            rows,
            selected,
            bounds: Cell::default(),
            actions: Cell::default(),
            list: Cell::default(),
            first: Cell::default(),
            visible_rows: Default::default(),
        }
    }
}

impl App {
    pub(crate) fn link_is_work(&self) -> bool {
        self.link
            .as_ref()
            .and_then(|link| link.publisher.as_ref())
            .is_some_and(link::Runtime::work)
    }

    pub(crate) fn allows_remote_job(&self, device: &DeviceId, job_work: bool) -> bool {
        self.chat_strip
            .peers
            .iter()
            .find(|p| p.id == *device)
            .is_some_and(|p| p.allows_job(self.link_is_work(), job_work))
    }

    fn viewers(&self) -> impl Iterator<Item = (&crate::terminal::RemoteHost, u64)> {
        project_slots(&self.project, &self.saved_projects)
            .flat_map(|(_, p)| &p.workspaces)
            .flat_map(|w| &w.sessions)
            .filter_map(|s| Some((s.remote_host.as_ref()?, s.id)))
    }

    pub(super) fn viewer_session(&self, device: &DeviceId, job: &JobId) -> Option<u64> {
        self.viewers()
            .find(|(host, _)| &host.device == device && &host.job == job)
            .map(|(_, id)| id)
    }

    pub(crate) fn rebuild_chat_strip(&mut self) {
        let mut chips = std::mem::take(&mut self.chat_strip.chips);
        chips.clear();
        let mut names = Vec::new();
        let scope = &self.chat_strip.scope;
        let mut add = |key: ChatId, owner: &str, work, name: Option<_>, state, session| {
            let omit_host = *scope != Scope::All
                || chips
                    .last()
                    .is_some_and(|prev| prev.key.device == key.device && prev.work == work);
            let name = name.filter(|s: &&str| !s.is_empty()).unwrap_or("Chat");
            names.push(job_caption(name));
            let class = if work { " [Work]" } else { "" };
            let title = format!("{owner}{class}: {name}");
            let name_start = title.len() - name.len();
            chips.push(ChatChip {
                key,
                work,
                session,
                label_start: if omit_host { name_start } else { 0 },
                name_start,
                compact: None,
                title_width: 0,
                title,
                state,
            });
        };
        if !matches!(scope, Scope::Peer(_)) && !self.local_link_jobs().is_empty() {
            let open: HashMap<_, _> = self
                .link_ids
                .iter()
                .filter_map(|(&session, p)| Some((p.id.as_ref()?, session)))
                .collect();
            for job in self.local_link_jobs() {
                let session = open.get(&job.id).copied();
                if job.state != JobState::Stopped && (*scope != Scope::All || session.is_none()) {
                    add(
                        ChatId {
                            device: None,
                            job: job.id.clone(),
                        },
                        link::local_host_name(),
                        job.work,
                        job.description.as_deref(),
                        job.state,
                        session,
                    );
                }
            }
        }
        if *scope != Scope::Local && !self.remote_jobs.is_empty() {
            let open: HashMap<_, _> = self
                .viewers()
                .map(|(host, id)| ((&host.device, host.job.as_str()), id))
                .collect();
            for job in &self.remote_jobs {
                if !job.reachable
                    || job.state == JobState::Stopped
                    || matches!(scope, Scope::Peer(id) if *id != job.device)
                {
                    continue;
                }
                let session = open.get(&(&job.device, job.id.as_str())).copied();
                if (*scope != Scope::All || session.is_none())
                    && let Ok(id) = job.id.parse()
                {
                    add(
                        ChatId {
                            device: Some(job.device.clone()),
                            job: id,
                        },
                        &job.owner,
                        job.work,
                        job.description.as_deref(),
                        job.state,
                        session,
                    );
                }
            }
        }
        let mut rest = names.as_slice();
        for host in chips.chunk_by_mut(|a, b| a.key.device == b.key.device && a.work == b.work) {
            let (names, tail) = rest.split_at(host.len());
            name_host_chats(host, names);
            rest = tail;
        }
        self.chat_strip.chips = chips;
    }

    fn device_filter(&self) -> ChatMenu {
        let work = self.link_is_work();
        let mut rows = Vec::with_capacity(2 + self.chat_strip.peers.len());
        rows.push(ChatMenuRow {
            label: "All devices".into(),
            hint: "",
            offload: None,
            choice: Choice::Filter(Scope::All),
        });
        rows.push(ChatMenuRow {
            label: link::local_host_name().into(),
            hint: if work {
                "this device · work"
            } else {
                "this device"
            },
            offload: None,
            choice: Choice::Filter(Scope::Local),
        });
        for p in &self.chat_strip.peers {
            rows.push(ChatMenuRow {
                label: p.label.clone(),
                hint: match (p.allows_job(work, p.work), p.reachable) {
                    (false, false) => "status only · offline",
                    (false, true) => "status only · online",
                    (true, false) => "offline",
                    (true, true) => "online",
                },
                offload: None,
                choice: Choice::Filter(Scope::Peer(p.id.clone())),
            });
        }
        let selected = rows
            .iter()
            .position(|r| matches!(&r.choice, Choice::Filter(s) if *s == self.chat_strip.scope))
            .unwrap_or(0);
        ChatMenu::new(
            ChatMenuKind::Filter,
            "Filter chats by device",
            rows,
            selected,
        )
    }

    pub(crate) fn open_chat_filter(&mut self) {
        self.modal = Some(Modal::ChatMenu(self.device_filter()));
    }

    /// A device can disconnect, change its label or disappear while the picker is open.
    pub(super) fn refresh_chat_menu(&mut self, devices_changed: bool) {
        let Some(Modal::ChatMenu(old)) = &self.modal else {
            return;
        };
        let kind = old.kind;
        if kind == ChatMenuKind::Filter && !devices_changed {
            return;
        }
        let highlighted = old.rows.get(old.selected).map(|row| row.choice.clone());
        let first = old.first.get();
        let mut menu = match kind {
            ChatMenuKind::Filter => self.device_filter(),
            ChatMenuKind::Chats => {
                self.rebuild_chat_strip();
                self.device_chats()
            }
            ChatMenuKind::Offload => self.offload_jobs(),
        };
        if let Some(index) = menu
            .rows
            .iter()
            .position(|r| Some(&r.choice) == highlighted.as_ref())
        {
            menu.selected = index;
        }
        menu.first.set(first);
        self.modal = Some(Modal::ChatMenu(menu));
    }

    fn open_chat(&mut self, key: &ChatId) -> Result<()> {
        if let Some(device) = &key.device {
            return self.view_job(device, key.job.as_str());
        } else {
            let Some(job) = self
                .local_link_jobs()
                .iter()
                .find(|j| j.id == key.job && j.state != JobState::Stopped)
            else {
                return Ok(());
            };
            if let Some(session) = self.local_job_session(&job.id)
                && let Some((slot, workspace, index)) = self.find_session(session)
            {
                return self.focus_tab(slot, workspace, Some(index));
            }
        }
        self.show_alert("Chat", "This chat is open in another Crit window.");
        Ok(())
    }

    fn device_chats(&self) -> ChatMenu {
        let focused = self.focused_session().map(|s| s.id);
        let selected = self
            .chat_strip
            .chips
            .iter()
            .position(|c| focused.is_some() && c.session == focused)
            .unwrap_or(0);
        let rows = self
            .chat_strip
            .chips
            .iter()
            .map(|c| ChatMenuRow {
                label: if self.chat_strip.is_filtered() {
                    c.label()
                } else {
                    &c.title
                }
                .to_owned(),
                hint: c.state.as_str(),
                offload: None,
                choice: Choice::Chat(c.key.clone()),
            })
            .collect();
        let title = if self.chat_strip.is_filtered() {
            "Chats on this device"
        } else {
            "Chats"
        };
        ChatMenu::new(ChatMenuKind::Chats, title, rows, selected)
    }

    pub(super) fn open_chat_chip(&mut self, which: Option<usize>) -> Result<()> {
        if let Some(index) = which {
            if let Some(chip) = self.chat_strip.chips.get(index) {
                return self.open_chat(&chip.key.clone());
            }
        } else {
            self.modal = Some(Modal::ChatMenu(self.device_chats()));
        }
        Ok(())
    }

    pub(super) fn open_offload_jobs(&mut self) {
        self.refresh_link_jobs();
        self.modal = Some(Modal::ChatMenu(self.offload_jobs()));
    }

    fn offload_jobs(&self) -> ChatMenu {
        let mut rows = Vec::new();
        let local_panes: HashMap<_, _> = project_slots(&self.project, &self.saved_projects)
            .flat_map(|(_, project)| &project.workspaces)
            .flat_map(|workspace| &workspace.sessions)
            .filter_map(|pane| Some((self.link_ids.get(&pane.id)?.id.as_ref()?, pane)))
            .collect();
        for job in self
            .local_link_jobs()
            .iter()
            .filter(|j| j.state != JobState::Stopped)
        {
            let action = self
                .local_offload_session(local_panes.get(&job.id).copied(), job.work)
                .map(|_| "Send to…");
            rows.push(ChatMenuRow::offload(
                ChatId {
                    device: None,
                    job: job.id.clone(),
                },
                job.description.as_deref(),
                link::local_host_name(),
                job.work,
                action,
            ));
        }
        for row in self
            .remote_jobs
            .iter()
            .filter(|j| j.state != JobState::Stopped)
        {
            let Ok(job) = row.id.parse::<JobId>() else {
                continue;
            };
            let action = self
                .check_viewer_access(&row.device, Some(row))
                .map(|_| "Offload here")
                .map_err(|reason| reason.label());
            rows.push(ChatMenuRow::offload(
                ChatId {
                    device: Some(row.device.clone()),
                    job,
                },
                row.description.as_deref(),
                &row.owner,
                row.work,
                action,
            ));
        }
        let focus = self.focused_session().and_then(|pane| {
            let (device, job) = match &pane.remote_host {
                Some(host) => (Some(host.device.clone()), host.job.clone()),
                None => (None, self.link_ids.get(&pane.id)?.id.clone()?),
            };
            Some(Choice::Offload(ChatId { device, job }))
        });
        let selected = rows
            .iter()
            .position(|row| Some(&row.choice) == focus.as_ref())
            .unwrap_or(0);
        ChatMenu::new(ChatMenuKind::Offload, "Offload jobs", rows, selected)
    }

    fn local_offload_session(
        &self,
        pane: Option<&Session>,
        work: bool,
    ) -> std::result::Result<u64, &'static str> {
        let pane = pane.ok_or("Open in another Crit window")?;
        if !live_link_pane(pane) {
            return Err("Session closed");
        }
        if !AgentKind::from_kind(&pane.kind).is_some_and(AgentKind::can_move_chat) {
            return Err(if pane.kind == "opencode" {
                crate::chat_transfer::OPENCODE_MOVE_UNSUPPORTED
            } else {
                "View only"
            });
        }
        if self.chat_strip.peers.is_empty() {
            return Err("Pair a device");
        }
        if !self
            .chat_strip
            .peers
            .iter()
            .any(|p| p.reachable && p.allows_job(self.link_is_work(), work))
        {
            return Err("No eligible device online");
        }
        Ok(pane.id)
    }

    fn select_offload(&mut self, key: &ChatId) -> Result<()> {
        if let Some(device) = &key.device {
            let row = self
                .viewer_job(device, &key.job)
                .map_err(|reason| anyhow::anyhow!("{}", reason.label()))?;
            self.modal = Some(Modal::Confirm(Confirm::Fetch {
                device: device.clone(),
                job: key.job.clone(),
                owner: row.owner.clone(),
                description: row.description.clone().unwrap_or_else(|| "Chat".into()),
                pointer: Default::default(),
            }));
        } else {
            let job = self
                .local_link_jobs()
                .iter()
                .find(|j| j.id == key.job && j.state != JobState::Stopped)
                .context("This chat is no longer active.")?;
            let pane = self
                .local_job_session(&key.job)
                .and_then(|id| self.find_session(id))
                .map(|(slot, workspace, index)| {
                    &self.project_at(slot).workspaces[workspace].sessions[index]
                });
            let session = self
                .local_offload_session(pane, job.work)
                .map_err(anyhow::Error::msg)?;
            self.begin_move(session)?;
        }
        Ok(())
    }

    pub(super) fn chat_menu_key(&mut self, menu: &mut ChatMenu, key: KeyEvent) -> Result<bool> {
        if menu.is_offload() && keys::action(key) == Some(Action::OffloadJobs) {
            return Ok(false);
        }
        if key.code != KeyCode::Enter {
            navigate(key, &mut menu.selected, menu.rows.len());
            return Ok(true);
        }
        if let Some(row) = menu.rows.get(menu.selected) {
            if row.unavailable() {
                self.show_alert("Offload unavailable", row.hint);
                return Ok(true);
            }
            match &row.choice {
                Choice::Filter(scope) => {
                    if let Scope::Peer(id) = scope {
                        anyhow::ensure!(
                            self.chat_strip.peers.iter().any(|p| p.id == *id),
                            "That device is no longer paired."
                        );
                    }
                    if self.chat_strip.scope != *scope {
                        self.chat_strip.scope = scope.clone();
                        self.tab_views.clear();
                        self.tab_hits.clear();
                        self.chat_strip.hits.clear();
                        self.chat_strip.filter_hit = None;
                    }
                }
                Choice::Chat(key) => self.open_chat(key)?,
                Choice::Offload(key) => self.select_offload(key)?,
            }
        } else {
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn chat_menu_mouse(&mut self, mouse: MouseEvent) -> Result<bool> {
        let Some(Modal::ChatMenu(menu)) = &mut self.modal else {
            return Ok(false);
        };
        if menu.bounds.get().is_empty() {
            return Ok(false);
        }
        let list = menu.list.get();
        let at = (mouse.column, mouse.row).into();
        let inside = list.contains(at);
        let actions = menu.actions.get();
        let key = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if inside => {
                let Some(&index) = menu
                    .visible_rows
                    .borrow()
                    .get(usize::from(mouse.row - list.y))
                else {
                    return Ok(false);
                };
                menu.selected = index;
                KeyCode::Enter
            }
            MouseEventKind::Down(MouseButton::Left) if actions.accept.contains(at) => {
                KeyCode::Enter
            }
            MouseEventKind::Down(MouseButton::Left)
                if actions.back.contains(at) || !menu.bounds.get().contains(at) =>
            {
                KeyCode::Esc
            }
            MouseEventKind::ScrollUp if inside => KeyCode::Up,
            MouseEventKind::ScrollDown if inside => KeyCode::Down,
            _ => return Ok(false),
        };
        self.modal_key(KeyEvent::new(key, KeyModifiers::NONE))?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offload_keeps_its_selected_job_across_refresh_and_rechecks_trust_on_confirm() {
        let mut app = crate::app::strip_test_app();
        let device: DeviceId = "1".repeat(32).parse().unwrap();
        let job: JobId = "2".repeat(32).parse().unwrap();
        let peer = |trusted, label: &str| PeerView {
            device: device.clone(),
            label: label.into(),
            work: true,
            work_trusted: trusted,
            reachable: true,
            jobs: vec![link::Published {
                id: job.clone(),
                state: JobState::Idle,
                work: true,
                description: Some("Long conversation about the client’s export format".into()),
            }],
        };
        app.set_link_peers(vec![peer(true, "Workbox")]);
        app.open_offload_jobs();
        app.set_link_peers(vec![peer(true, "Office")]);
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!("missing picker");
        };
        let row = &menu.rows[menu.selected];
        assert!(row.label.contains("Office [Work]"));
        let narrow = row.fit_label(24);
        assert!(
            narrow.width() <= 24 && narrow.contains("…") && narrow.ends_with("[Work]"),
            "{narrow}"
        );
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::Confirm(Confirm::Fetch { device: d, job: j, .. })) if d == &device && j == &job)
        );
        app.set_link_peers(vec![peer(false, "Office")]);
        let error = app
            .modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .unwrap_err();
        assert!(error.to_string().contains("Status only"), "{error}");
        assert!(app.link_requests.is_empty());
    }

    #[test]
    fn clicking_a_tab_after_its_job_disappeared_is_silent() {
        let mut app = crate::app::strip_test_app();
        let device: DeviceId = "1".repeat(32).parse().unwrap();
        app.set_link_peers(vec![PeerView {
            device: device.clone(),
            label: "Workbox".into(),
            work: false,
            work_trusted: false,
            reachable: true,
            jobs: Vec::new(),
        }]);
        let next = app.next_session;
        for device in [Some(device), None] {
            app.open_chat(&ChatId {
                device,
                job: "2".repeat(32).parse().unwrap(),
            })
            .unwrap();
            assert_eq!(app.next_session, next);
            assert!(app.modal.is_none() && app.alert.is_none());
        }
    }

    #[test]
    fn pointer_opened_filter_captures_keys_without_changing_pane_routing_mode() {
        let mut app = crate::app::strip_test_app();
        app.native_keys = true;
        app.chat_strip.filter_hit = Some(Rect::new(0, 0, 6, 1));
        app.handle(Event::Input(crossterm::event::Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })))
        .unwrap();
        for code in [KeyCode::Down, KeyCode::Enter] {
            app.handle(Event::Input(crossterm::event::Event::Key(KeyEvent::new(
                code,
                KeyModifiers::NONE,
            ))))
            .unwrap();
        }
        assert!(app.chat_strip.is_filtered());
        assert!(app.modal.is_none());
        assert!(app.native_keys);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::draw_window(frame, &mut app, true);
            })
            .unwrap();
        let filter = || {
            Event::DesktopPalette(crate::desktop_frame::PaletteInput {
                request: 0,
                action: crate::desktop_frame::PaletteAction::Toolbar {
                    target: crate::desktop_frame::ToolbarTarget::Filter,
                },
            })
        };
        assert!(app.handle(filter()).unwrap());
        assert!(app.native_keys && app.modal.is_some());
        assert!(!app.handle(filter()).unwrap());
    }

    #[test]
    fn device_filter_survives_an_empty_or_renamed_peer_but_not_a_replacement() {
        let mut app = crate::app::strip_test_app();
        let peer = |id: &str, label: &str, reachable| PeerView {
            device: id.repeat(32).parse().unwrap(),
            label: label.into(),
            work: false,
            work_trusted: false,
            reachable,
            jobs: Vec::new(),
        };
        app.set_link_peers(vec![peer("1", "Linux", true)]);
        app.open_chat_filter();
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!("missing device menu");
        };
        assert_eq!(menu.rows[1].label, link::local_host_name());
        assert_eq!(menu.rows[1].hint, "this device");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.modal_key(key(KeyCode::End)).unwrap();
        app.modal_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(app.chat_strip.filter_label(), Some("Linux"));

        app.open_chat_filter();
        app.set_link_peers(vec![peer("1", "Studio", false)]);
        assert_eq!(app.chat_strip.filter_label(), Some("Studio"));
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!("missing device menu")
        };
        let row = &menu.rows[menu.selected];
        assert_eq!((row.label.as_str(), row.hint), ("Studio", "offline"));

        // A new pairing may reuse the same display name while the menu is open.
        app.set_link_peers(vec![peer("2", "Studio", true)]);
        app.modal_key(key(KeyCode::Enter)).unwrap();
        assert_eq!(app.chat_strip.filter_label(), Some("All"));
        app.set_link_peers(vec![]);
        assert_eq!(app.chat_strip.filter_label(), None);
    }
}
