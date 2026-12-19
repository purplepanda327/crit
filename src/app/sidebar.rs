//! The list beside the terminals: every open chat by device and project, or by what needs
//! attention. It owns no process, and a click takes the same path as a click on a tab.
use super::chat_strip::{ChatId, PairedDevice, job_parts};
use super::*;
use crate::link::{DeviceId, JobState};
use crate::ui::TabIndicator;
use crossterm::event::MouseEvent;
use std::borrow::Cow;
use std::ffi::OsStr;
use std::hash::{DefaultHasher, Hash, Hasher};

/// A narrower window keeps its tab row instead.
pub(crate) const MIN_WINDOW: u16 = 80;
const MIN_TERMINAL: u16 = 50;
const MIN_COLUMNS: u16 = 25;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Order {
    #[default]
    Project,
    Activity,
}

/// What a click does. Targets hold IDs, so they stay correct when a chat closes or moves
/// between the frame that drew them and the click.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Session(u64),
    /// A workspace without a session, by `Workspace::instance`.
    Workspace(u64),
    /// A checkout without a tab, by its `Project::order` and its `Worktree::id`.
    Tree {
        project: u64,
        tree: String,
    },
    /// Remove the linked checkout that a row stands for, after its dialog has asked.
    Trash {
        project: u64,
        tree: String,
    },
    Job(ChatId),
    /// Start something in the project with this `Project::order`.
    New(u64),
    Order,
    Toggle,
    NextWaiting,
}

#[derive(Default)]
pub(crate) struct Sidebar {
    pub open: bool,
    /// `crit desktop` draws its own tabs over the rows the sidebar's heading needs.
    pub native_window: bool,
    /// Columns chosen by dragging the edge, which is the last of them.
    pub width: Option<u16>,
    pub order: Order,
    pub scroll: usize,
    /// The row last scrolled into view. Until the focus moves, the wheel decides.
    pub revealed: Option<Target>,
    pub dragging: bool,
    pub motion: ui::SidebarMotion,
    /// The window and list of the last frame, and what each part of them does.
    pub window: u16,
    pub area: Rect,
    pub hits: Vec<(Rect, Target)>,
}

impl Sidebar {
    pub fn restore(saved: Option<&restore::SavedSidebar>, native_window: bool) -> Self {
        let saved = saved.cloned().unwrap_or_default();
        Self {
            open: saved.open,
            width: saved.columns,
            order: if saved.by_activity {
                Order::Activity
            } else {
                Order::Project
            },
            native_window,
            ..Self::default()
        }
    }

    pub fn saved(&self) -> restore::SavedSidebar {
        restore::SavedSidebar {
            open: self.open,
            columns: self.width,
            by_activity: self.order == Order::Activity,
        }
    }

    /// Whether the window has room for the sidebar, and so for the button that shows it.
    pub fn fits(&self, window: u16) -> bool {
        !self.native_window && window >= MIN_WINDOW
    }

    /// Columns the terminals give up, including the edge; 0 while it is hidden.
    pub fn columns(&self, window: u16) -> u16 {
        if !self.open || !self.fits(window) {
            return 0;
        }
        let most = (window - MIN_TERMINAL).min(window / 2);
        self.width
            .unwrap_or((window / 5).clamp(28, 36))
            .clamp(MIN_COLUMNS, most)
    }
}

/// What a row reports.
#[derive(Clone, Copy)]
pub(crate) struct Status<'a> {
    pub mark: TabIndicator,
    /// Why a blocked program waits (`permission`, `question`, `auth`), and what it asks.
    pub kind: Option<&'static str>,
    pub message: Option<&'a str>,
    /// Percent of its work that a program reports as done.
    pub progress: Option<u8>,
}

impl Status<'_> {
    /// The group a status belongs to in activity order, most urgent first.
    fn rank(status: Option<Self>) -> usize {
        match status.map(|status| status.mark) {
            Some(TabIndicator::Blocked | TabIndicator::Error { unread: true }) => 0,
            Some(TabIndicator::Done | TabIndicator::Error { unread: false }) => 1,
            Some(TabIndicator::Working) => 2,
            None => 3,
        }
    }
}

const ACTIVITY: [&str; 4] = ["needs you", "finished", "working", "idle"];

pub(crate) struct Row<'a> {
    /// The branch, or the program in a plain folder.
    pub label: Cow<'a, str>,
    /// The pane's name or program.
    pub detail: Cow<'a, str>,
    /// Several rows share `label`, so `detail` has to stay readable.
    pub shared: bool,
    pub project: Cow<'a, str>,
    /// Set for chats of a paired device.
    pub device: Option<&'a str>,
    pub status: Option<Status<'a>>,
    pub active: bool,
    pub target: Target,
    /// What the 🗑 at the end of the row does, on the rows that have one.
    pub trash: Option<Target>,
    pub key: u64,
}

/// Tells the same entry in the next frame, wherever it is by then and whatever it says.
pub(crate) fn key(parts: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

impl Row<'_> {
    pub fn needs_you(&self) -> bool {
        Status::rank(self.status) == 0
    }
}

pub(crate) enum Entry<'a> {
    Device {
        name: &'a str,
        note: &'static str,
        key: u64,
    },
    /// A project, or a state in activity order. `new` is the project `+` starts something in.
    Group {
        name: Cow<'a, str>,
        new: Option<u64>,
        key: u64,
    },
    Row(Row<'a>),
}

impl Entry<'_> {
    pub fn key(&self) -> u64 {
        match self {
            Entry::Device { key, .. } | Entry::Group { key, .. } => *key,
            Entry::Row(row) => row.key,
        }
    }
}

fn session_status(session: &Session) -> Option<Status<'_>> {
    let mark = TabIndicator::for_session(session)?;
    let detail = session.program_status.as_ref().map(|report| &report.detail);
    let message = match detail {
        Some(detail) => &detail.message,
        None => &session.message,
    };
    Some(Status {
        mark,
        kind: detail.and_then(|detail| detail.kind),
        message: message
            .as_deref()
            .filter(|_| matches!(mark, TabIndicator::Blocked)),
        progress: detail.and_then(|detail| detail.progress),
    })
}

fn job_status(state: JobState) -> Option<Status<'static>> {
    let mark = match state {
        JobState::Running => TabIndicator::Working,
        JobState::Waiting => TabIndicator::Blocked,
        JobState::Idle | JobState::Stopped => return None,
    };
    Some(Status {
        mark,
        kind: None,
        message: None,
        progress: None,
    })
}

/// Branch and program as a row shows them. A plain folder has no branch to show.
fn named<'a>(branch: Option<&'a str>, program: Cow<'a, str>) -> (Cow<'a, str>, Cow<'a, str>) {
    match branch.filter(|branch| *branch != "terminal") {
        Some(branch) => (Cow::Borrowed(branch), program),
        None => (program, Cow::Borrowed("")),
    }
}

fn add_group<'a>(entries: &mut Vec<Entry<'a>>, device: &DeviceId, mut rows: Vec<Row<'a>>) {
    rows.sort_by(|a, b| (&a.project, &a.label, &a.detail).cmp(&(&b.project, &b.label, &b.detail)));
    let mut last = Cow::Borrowed("");
    for row in rows {
        if row.project != last {
            last = row.project.clone();
            entries.push(Entry::Group {
                name: last.clone(),
                new: None,
                key: key((device, &last)),
            });
        }
        entries.push(Entry::Row(row));
    }
}

impl App {
    /// A row for one tab, or `None` when everything in it belongs to a paired device.
    fn tab_row<'a>(&'a self, view: &'a WorkspaceView, name: &Cow<'a, str>) -> Option<Row<'a>> {
        let project = self.project_at(view.project);
        let work = &project.workspaces[view.workspace];
        let mut panes = ui::view_sessions(work, view, &self.chat_strip)
            .filter(|(_, pane)| pane.remote_host.is_none())
            .peekable();
        if panes.peek().is_none() && !work.sessions.is_empty() {
            return None;
        }
        let here = view.project.is_none() && view.workspace == self.focused_index();
        let focused = self.focused_session_index();
        let mut active = here && work.sessions.is_empty();
        let mut first = None;
        let mut selected = None;
        let mut current = None;
        let mut status: Option<Status> = None;
        let mut detail = Cow::Borrowed("");
        for (index, pane) in panes {
            if here && index == focused {
                active = true;
                current = Some(pane.id);
            }
            first.get_or_insert(pane.id);
            if index == work.selected {
                selected = Some(pane.id);
            }
            let pane_name = pane.label.as_deref().unwrap_or(&pane.kind);
            if detail.is_empty() {
                detail = Cow::Borrowed(pane_name);
            } else {
                detail = Cow::Owned(format!("{detail} + {pane_name}"));
            }
            status = [status, session_status(pane)]
                .into_iter()
                .flatten()
                .max_by_key(|status| status.mark.priority());
        }
        if detail.is_empty() {
            detail = Cow::Borrowed("no session");
        }
        // The tab row numbers programs that would otherwise look the same.
        let shared = view.suffix().filter(|_| view.session.is_some());
        if let Some(suffix) = shared {
            detail = Cow::Borrowed(suffix);
        }
        let (label, detail) = if project.repository.is_none() && work.custom_name.is_none() {
            named(None, detail)
        } else {
            (Cow::Borrowed(work.label()), detail)
        };
        Some(Row {
            label,
            detail,
            shared: shared.is_some(),
            project: name.clone(),
            device: None,
            status,
            active,
            target: current
                .or(selected)
                .or(first)
                .map_or(Target::Workspace(work.instance), Target::Session),
            trash: self.trash(project, &work.tree),
            key: key((work.instance, first)),
        })
    }

    /// What the 🗑 of a row for `tree` does. Every linked checkout that Git lists has one, and
    /// its dialog tells why one cannot go; a repository keeps its main checkout.
    fn trash(&self, project: &Project, tree: &Worktree) -> Option<Target> {
        let linked = project.repository.is_some()
            && project
                .trees
                .iter()
                .any(|listed| listed.id == tree.id && !listed.is_main && !listed.bare);
        // In pane-key mode its dialog would not get the keyboard.
        (linked && !self.native_keys && !self.pending_removals.contains_key(&tree.id)).then(|| {
            Target::Trash {
                project: project.order,
                tree: tree.id.clone(),
            }
        })
    }

    /// A row for a checkout that has no tab, so that none stays on disk unseen.
    fn tree_row<'a>(
        &'a self,
        project: &'a Project,
        tree: &'a Worktree,
        name: &Cow<'a, str>,
    ) -> Row<'a> {
        let detached = tree.branch.is_empty();
        // Detached checkouts have no name of their own: the folder tells them apart.
        let label = tree
            .path
            .file_name()
            .filter(|_| detached)
            .map_or(Cow::Borrowed(tree.label()), OsStr::to_string_lossy);
        let detail = if self.pending_removals.contains_key(&tree.id) {
            "removing"
        } else if tree.prunable {
            "missing"
        } else if detached {
            "detached"
        } else {
            ""
        };
        Row {
            label,
            detail: Cow::Borrowed(detail),
            shared: detached,
            project: name.clone(),
            device: None,
            status: None,
            active: false,
            target: Target::Tree {
                project: project.order,
                tree: tree.id.clone(),
            },
            trash: self.trash(project, tree),
            key: key(("checkout", project.order, &tree.id)),
        }
    }

    /// Every open chat, in the order of the list, or those on the device that the tab row's
    /// filter chose. In project order, the checkouts without a tab follow each project's
    /// chats. Needs `tab_views` to be current.
    pub(crate) fn sidebar_entries(&self, order: Order, filtered: bool) -> Vec<Entry<'_>> {
        let shown = |device| !filtered || self.chat_strip.in_scope(device);
        let mut entries = Vec::new();
        if shown(None) {
            self.own_rows(&mut entries);
            self.other_windows(&mut entries);
        }
        for peer in &self.chat_strip.peers {
            if shown(Some(&peer.id)) {
                self.paired_rows(peer, &mut entries);
            }
        }
        match order {
            Order::Project => entries,
            Order::Activity => by_activity(entries),
        }
    }

    /// The chats that wait for an answer on any device, and whether each has the focus.
    pub(crate) fn waiting_chats(&self) -> Vec<(bool, Target)> {
        self.sidebar_entries(Order::Project, false)
            .into_iter()
            .filter_map(|entry| match entry {
                Entry::Row(row) if row.needs_you() => Some((row.active, row.target)),
                _ => None,
            })
            .collect()
    }

    /// This window's tabs by project.
    fn own_rows<'a>(&'a self, entries: &mut Vec<Entry<'a>>) {
        if !self.chat_strip.peers.is_empty() {
            entries.push(Entry::Device {
                name: link::local_host_name(),
                note: "",
                key: key("this device"),
            });
        }
        for (slot, project) in project_slots(&self.project, &self.saved_projects) {
            let twin = project_slots(&self.project, &self.saved_projects)
                .any(|(_, other)| other.order != project.order && other.name == project.name);
            let folder = project
                .main_checkout()
                .or_else(|| Some(project.workspaces.first()?.tree.path.as_path()))
                .and_then(Path::parent)
                .and_then(Path::file_name);
            let name = match folder.filter(|_| twin) {
                Some(folder) => Cow::Owned(format!("{} · {}", project.name, folder.display())),
                None => Cow::Borrowed(project.name.as_str()),
            };
            let mut heading = Some(Entry::Group {
                name: name.clone(),
                // In pane-key mode its dialog would not get the keyboard.
                new: (!self.native_keys).then_some(project.order),
                key: key(("project", project.order)),
            });
            let mut shown = Vec::new();
            for view in self.tab_views.iter().filter(|view| view.project == slot) {
                if let Some(row) = self.tab_row(view, &name) {
                    shown.push(&project.workspaces[view.workspace].tree.id);
                    entries.extend(heading.take());
                    entries.push(Entry::Row(row));
                }
            }
            // Opening one takes a dialog, which in pane-key mode would not get the keyboard.
            let rest = project.trees.iter().filter(|tree| {
                project.repository.is_some()
                    && !self.native_keys
                    && !tree.bare
                    && !shown.contains(&&tree.id)
            });
            for tree in rest {
                entries.extend(heading.take());
                entries.push(Entry::Row(self.tree_row(project, tree, &name)));
            }
        }
    }

    /// Chats of this device that another Crit window owns.
    fn other_windows<'a>(&'a self, entries: &mut Vec<Entry<'a>>) {
        let mut heading = Some(Entry::Group {
            name: Cow::Borrowed("other windows"),
            new: None,
            key: key("other windows"),
        });
        for job in self.local_link_jobs() {
            if job.state == JobState::Stopped || self.local_job_session(&job.id).is_some() {
                continue;
            }
            let name = job.description.as_deref().unwrap_or("Chat");
            let (project, label, detail) = match job_parts(name) {
                Some((agent, project, branch)) => {
                    let (label, detail) = named(branch, Cow::Borrowed(agent));
                    (project, label, detail)
                }
                None => ("", Cow::Borrowed(name), Cow::Borrowed("")),
            };
            entries.extend(heading.take());
            entries.push(Entry::Row(Row {
                label,
                detail: if project.is_empty() {
                    detail
                } else {
                    Cow::Borrowed(project)
                },
                shared: false,
                project: Cow::Borrowed(project),
                device: None,
                status: job_status(job.state),
                active: false,
                target: Target::Job(ChatId {
                    device: None,
                    job: job.id.clone(),
                }),
                trash: None,
                key: key(job.id.as_str()),
            }));
        }
    }

    /// The live chats of one paired device, by project.
    fn paired_rows<'a>(&'a self, peer: &'a PairedDevice, entries: &mut Vec<Entry<'a>>) {
        let focused = self.focused_session().map(|pane| pane.id);
        let mut viewers: Vec<_> = project_slots(&self.project, &self.saved_projects)
            .flat_map(|(_, project)| &project.workspaces)
            .flat_map(|work| &work.sessions)
            .filter_map(|pane| Some((pane.remote_host.as_ref()?, pane)))
            .filter(|(host, _)| host.device == peer.id)
            .collect();
        let mut rows = Vec::new();
        for job in &self.remote_jobs {
            if job.device != peer.id || !job.reachable || job.state == JobState::Stopped {
                continue;
            }
            let Ok(id) = job.id.parse() else { continue };
            let viewer = viewers
                .iter()
                .position(|(host, _)| host.job == id)
                .map(|at| viewers.swap_remove(at).1.id);
            let name = job.description.as_deref().filter(|name| !name.is_empty());
            let name = name.unwrap_or("Chat");
            let (project, (label, detail)) = match job_parts(name) {
                Some((agent, project, branch)) => (project, named(branch, Cow::Borrowed(agent))),
                None => ("", (Cow::Borrowed(name), Cow::Borrowed(""))),
            };
            rows.push(Row {
                label,
                detail,
                shared: false,
                project: match (job.work, project) {
                    (false, project) => Cow::Borrowed(project),
                    (true, "") => Cow::Borrowed("[Work]"),
                    (true, project) => Cow::Owned(format!("{project} [Work]")),
                },
                device: Some(&peer.label),
                status: job_status(job.state),
                active: viewer.is_some() && viewer == focused,
                key: key((&job.device, job.id.as_str())),
                trash: None,
                target: viewer.map_or_else(
                    || {
                        Target::Job(ChatId {
                            device: Some(job.device.clone()),
                            job: id,
                        })
                    },
                    Target::Session,
                ),
            });
        }
        // A view that outlived its job keeps the last screen until it is closed.
        for (host, pane) in viewers.into_iter().filter(|_| peer.reachable) {
            rows.push(Row {
                label: Cow::Borrowed(pane.label.as_deref().unwrap_or("Chat")),
                detail: Cow::Borrowed("ended"),
                shared: false,
                project: Cow::Borrowed(""),
                device: Some(&peer.label),
                status: None,
                active: Some(pane.id) == focused,
                target: Target::Session(pane.id),
                trash: None,
                key: key((&host.device, host.job.as_str())),
            });
        }
        entries.push(Entry::Device {
            name: &peer.label,
            note: match (peer.reachable, rows.is_empty()) {
                (false, _) => "offline",
                (true, true) => "no live chats",
                (true, false) => "",
            },
            key: key(("device", &peer.id)),
        });
        add_group(entries, &peer.id, rows);
    }

    pub(super) fn toggle_sidebar(&mut self) {
        if self.sidebar.native_window {
            self.show_alert(
                "Sidebar",
                "The sidebar is not available in crit desktop yet.",
            );
            return;
        }
        self.sidebar.open = !self.sidebar.open;
        self.sidebar.motion.toggled = true;
        self.sidebar.dragging = false;
        self.sidebar.revealed = None;
        // Every pane changes width. Zoom and the split stay as they are.
        let zoomed = self.zoomed;
        self.workspace_changed();
        self.zoomed = zoomed;
        if self.sidebar.open && self.sidebar.window != 0 && self.sidebar.window < MIN_WINDOW {
            self.show_alert(
                "Sidebar",
                format!(
                    "The sidebar appears once this window is at least {MIN_WINDOW} columns wide."
                ),
            );
        }
    }

    pub(super) fn toggle_sidebar_order(&mut self) {
        self.sidebar.order = match self.sidebar.order {
            Order::Project => Order::Activity,
            Order::Activity => Order::Project,
        };
        self.sidebar.scroll = 0;
        self.sidebar.revealed = None;
        self.state_dirty = true;
        if self.sidebar.columns(self.sidebar.window.max(MIN_WINDOW)) == 0 {
            self.toggle_sidebar();
        }
    }

    /// Moves the edge while it is being dragged; returns whether it was.
    pub(super) fn drag_sidebar(&mut self, mouse: MouseEvent) -> bool {
        if !self.sidebar.dragging {
            return false;
        }
        match mouse.kind {
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                self.sidebar.width = Some(mouse.column.saturating_add(1));
                // Keep what is shown, not how far past a limit the pointer went.
                self.sidebar.width = Some(self.sidebar.columns(self.sidebar.window));
                if matches!(mouse.kind, MouseEventKind::Up(_)) {
                    self.finish_sidebar_drag();
                }
                true
            }
            // The release can be lost to a dialog that opened meanwhile.
            MouseEventKind::Down(_) | MouseEventKind::Moved => {
                self.finish_sidebar_drag();
                false
            }
            _ => false,
        }
    }

    pub(super) fn finish_sidebar_drag(&mut self) {
        self.state_dirty |= std::mem::take(&mut self.sidebar.dragging);
    }

    /// Handles a press or the wheel over the sidebar. Returns whether to draw a frame, or
    /// `None` when the pointer is elsewhere.
    pub(super) fn sidebar_mouse(&mut self, mouse: MouseEvent) -> Result<Option<bool>> {
        let at = (mouse.column, mouse.row).into();
        let press = mouse.kind == MouseEventKind::Down(MouseButton::Left);
        if press
            && let Some((_, target)) = self.sidebar.hits.iter().find(|(area, _)| area.contains(at))
        {
            let target = target.clone();
            self.open_sidebar_target(&target)?;
            return Ok(Some(true));
        }
        if !self.sidebar.area.contains(at) {
            return Ok(None);
        }
        Ok(Some(match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.sidebar.dragging = mouse.column + 1 == self.sidebar.area.right();
                self.sidebar.dragging
            }
            MouseEventKind::ScrollUp => {
                let before = self.sidebar.scroll;
                self.sidebar.scroll = before.saturating_sub(3);
                before != self.sidebar.scroll
            }
            MouseEventKind::ScrollDown => {
                // The next frame stops at the last page.
                self.sidebar.scroll += 3;
                true
            }
            _ => false,
        }))
    }

    /// Whether a chat's terminal can be shown in this window.
    fn opens_here(&self, target: &Target) -> bool {
        let Target::Job(chat) = target else {
            return true;
        };
        chat.device.as_ref().is_some_and(|device| {
            self.remote_jobs.iter().any(|job| {
                job.device == *device
                    && job.id == chat.job.as_str()
                    && self.allows_remote_job(device, job.work)
            })
        })
    }

    /// The waiting chat after the focused one. Opening a chat that shares only its status
    /// explains that, so those come up once no other chat is left to answer.
    fn next_waiting(&self) -> Option<Target> {
        let mut waiting = self.waiting_chats();
        let after = waiting.iter().position(|(active, _)| *active);
        waiting.rotate_left(after.map_or(0, |at| at + 1));
        let next = waiting
            .iter()
            .position(|(active, target)| !active && self.opens_here(target))
            .unwrap_or(0);
        waiting.into_iter().nth(next).map(|(_, target)| target)
    }

    /// Opens a tab on a checkout that the sidebar lists without one.
    fn open_listed_checkout(&mut self, order: u64, id: &str) -> Result<()> {
        let Some(slot) = self.project_slot(order) else {
            return Ok(());
        };
        let project = self.project_at(slot);
        let tree = project.trees.iter().find(|tree| tree.id == id);
        let (Some(common), Some(tree)) = (project.common_dir(), tree) else {
            return Ok(());
        };
        if !tree.is_checkout() {
            self.show_alert(
                "Worktree",
                "This checkout's directory is missing. Its 🗑 removes what Git still keeps of it.",
            );
            return Ok(());
        }
        let (project, tree) = (common.to_path_buf(), tree.clone());
        self.choose_agent(AgentTarget::Checkout { project, tree })
    }

    fn open_sidebar_target(&mut self, target: &Target) -> Result<()> {
        match target {
            Target::Session(id) => {
                // The focused chat keeps its zoom and the focused side of its split.
                if self.focused_session().is_none_or(|pane| pane.id != *id) {
                    let Some((slot, workspace, session)) = self.find_session(*id) else {
                        return Ok(());
                    };
                    self.focus_tab(slot, workspace, Some(session))?;
                }
                self.reconnect_focused_viewer()?;
            }
            Target::Workspace(instance) => {
                let found = project_slots(&self.project, &self.saved_projects).find_map(
                    |(slot, project)| {
                        let at = project
                            .workspaces
                            .iter()
                            .position(|work| work.instance == *instance)?;
                        Some((slot, at))
                    },
                );
                if let Some((slot, workspace)) = found {
                    self.focus_tab(slot, workspace, None)?;
                }
            }
            Target::Tree { project, tree } => self.open_listed_checkout(*project, tree)?,
            Target::Trash { project, tree } => self.trash_checkout(*project, tree),
            Target::Job(chat) => self.open_chat(chat)?,
            Target::New(order) => {
                if let Some(slot) = self.project_slot(*order) {
                    if let Some(index) = slot {
                        self.switch_project(index, None)?;
                    }
                    self.run_command(IntentCommand::NewSession)?;
                }
            }
            Target::Order => self.toggle_sidebar_order(),
            Target::Toggle => self.toggle_sidebar(),
            Target::NextWaiting => {
                // A report since the last frame can have dropped the cached tabs.
                ui::refresh_tab_views(self);
                if let Some(target) = self.next_waiting() {
                    self.open_sidebar_target(&target)?;
                }
            }
        }
        Ok(())
    }
}

fn by_activity(entries: Vec<Entry<'_>>) -> Vec<Entry<'_>> {
    let mut groups: [Vec<Row<'_>>; 4] = Default::default();
    for entry in entries {
        if let Entry::Row(mut row) = entry {
            // This order is of chats: a checkout without one has no state, and no row here
            // stands for a checkout.
            if matches!(row.target, Target::Tree { .. }) {
                continue;
            }
            row.trash = None;
            if row.shared {
                row.label = Cow::Owned(format!("{} {}", row.label, row.detail));
            }
            // The heading names the state, so the row can say where the chat is.
            row.detail = match (row.device, row.project.is_empty()) {
                (Some(device), true) => Cow::Borrowed(device),
                (Some(device), false) => Cow::Owned(format!("{} @ {device}", row.project)),
                (None, _) => row.project.clone(),
            };
            row.shared = false;
            groups[Status::rank(row.status)].push(row);
        }
    }
    let mut entries = Vec::new();
    for (name, rows) in ACTIVITY.into_iter().zip(groups) {
        if !rows.is_empty() {
            entries.push(Entry::Group {
                name: Cow::Borrowed(name),
                new: None,
                key: key(("state", name)),
            });
            entries.extend(rows.into_iter().map(Entry::Row));
        }
    }
    entries
}

#[cfg(test)]
mod tests;
