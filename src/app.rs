use crate::outer_keys::OuterKeys;
mod chat_strip;
mod cleanup;
#[cfg(test)]
mod dashboard_popup_tests;
mod new_tab;
mod new_tab_pointer;
mod offload;
mod overview_actions;
mod resize;
mod services;
#[cfg(target_os = "macos")]
mod shutdown;
use crate::{
    checks, clipboard, compose,
    event::{ClipboardTarget, Event},
    integration::{self, AgentState},
    intent::{self, Agent as AgentKind, Command as IntentCommand, Plan},
    keys::{self, Action},
    kitty, link, restore,
    sandbox::{self, Sandbox},
    selection::Selection,
    settings::Settings,
    terminal::Session,
    ui, updates,
    worktree::{self, Worktree},
};
use anyhow::{Context, Result};
pub(crate) use chat_strip::{ChatMenu, ChatStrip, PairedDevice};
pub(crate) use cleanup::{Cleanup, CleanupStep};
use crossterm::{
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
        KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
pub(crate) use new_tab::{NewTabDestination, NewTabPicker, NewTabStep};
pub(crate) use new_tab_pointer::{NewTabHit, NewTabPointer};
pub(crate) use offload::{MoveJob, ViewerAction};
use overview_actions::OverviewTarget;
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect};
pub(crate) use services::{ServiceAction, ServiceInventory, StopService};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write as _,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutMode {
    Full,
    Vertical,
    Horizontal,
}
#[derive(Clone)]
pub enum Confirm {
    Quit(std::rc::Rc<NewTabPointer>),
    CloseWorktree {
        selected: usize,
    },
    CloseSession,
    StopEnvironment,
    StopCompose,
    OverviewStop {
        compose: bool,
        target: OverviewTarget,
        path: PathBuf,
        back: Option<Box<crate::overview::Overview>>,
    },
    /// Delete a checkout: `None` is the focused worktree, `Some` the one a worktree pane row names.
    RemoveWorktree {
        tree: Option<Worktree>,
    },
    /// Ask the owner of a linked job to move it to this device.
    Fetch {
        device: link::DeviceId,
        job: link::JobId,
        owner: String,
        description: String,
        pointer: std::rc::Rc<NewTabPointer>,
    },
}

pub struct ProjectPicker {
    pub base: PathBuf,
    pub terminal_path: Option<PathBuf>,
    pub input: String,
    pub projects: Vec<PathBuf>,
    pub selected: usize,
    pub searching: bool,
    pub pending: bool,
    request: u64,
    search_text: Vec<String>,
    matches: Vec<usize>,
    /// First row and page height from the last draw, shared by scrolling and page keys.
    viewport: Cell<(usize, usize)>,
    pub(crate) pointer: NewTabPointer,
}

enum ProjectSelection {
    Terminal,
    Folder(PathBuf),
}

impl ProjectPicker {
    fn new(base: PathBuf, jobs: &SyncSender<Job>, request: u64) -> Result<Self> {
        jobs.try_send(Job::Projects {
            request,
            base: base.clone(),
        })
        .context("command queue is busy")?;
        Ok(Self {
            base,
            terminal_path: None,
            input: String::new(),
            projects: Vec::new(),
            selected: 0,
            searching: true,
            pending: false,
            request,
            search_text: Vec::new(),
            matches: Vec::new(),
            viewport: Cell::new((0, 1)),
            pointer: NewTabPointer::default(),
        })
    }

    fn set_projects(&mut self, projects: Vec<PathBuf>) {
        self.search_text.clear();
        self.search_text.extend(
            projects
                .iter()
                .map(|path| path.to_string_lossy().to_lowercase()),
        );
        self.projects = projects;
        self.searching = false;
        self.filter();
    }

    fn filter(&mut self) {
        self.pointer.invalidate();
        let query = self.input.trim().to_lowercase();
        self.matches.clear();
        self.matches.extend(
            self.search_text
                .iter()
                .enumerate()
                .filter_map(|(index, text)| text.contains(&query).then_some(index)),
        );
        self.selected = 0;
    }

    pub fn visible_projects(&self, first: usize) -> impl ExactSizeIterator<Item = &PathBuf> {
        self.matches[first..]
            .iter()
            .map(|&index| &self.projects[index])
    }

    pub fn shows_terminal(&self) -> bool {
        self.terminal_path.is_some() && self.input.trim().is_empty()
    }

    pub fn row_count(&self) -> usize {
        self.matches.len() + usize::from(self.shows_terminal())
    }

    pub fn visible_rows(&self, height: usize) -> std::ops::Range<usize> {
        let count = self.row_count();
        let (first, _) = self.viewport.get();
        let first = first
            .min(self.selected)
            .max((self.selected + 1).saturating_sub(height))
            .min(count.saturating_sub(height));
        self.viewport.set((first, height));
        first..(first + height).min(count)
    }

    fn paste(&mut self, text: &str) {
        if self.pending {
            return;
        }
        let previous_len = self.input.len();
        paste_input(&mut self.input, text, 4096);
        if self.input.len() != previous_len {
            self.filter();
        }
    }

    fn key(&mut self, key: KeyEvent) -> Result<Option<ProjectSelection>> {
        if self.pending {
            return Ok(None);
        }
        match key.code {
            KeyCode::Enter => {
                if self.shows_terminal() && self.selected == 0 {
                    return Ok(Some(ProjectSelection::Terminal));
                }
                if let Some(path) = self.pointer.take_folder() {
                    return Ok(Some(ProjectSelection::Folder(path)));
                }
                let input = self.input.trim();
                let selected = self
                    .matches
                    .get(
                        self.selected
                            .saturating_sub(usize::from(self.shows_terminal())),
                    )
                    .map(|&index| &self.projects[index]);
                let path = if input.is_empty() {
                    selected.cloned()
                } else {
                    let explicit = Path::new(input).is_absolute()
                        || matches!(input, "~" | "." | "..")
                        || input.contains('/');
                    let path = project_path(input, &self.base)?;
                    if explicit {
                        Some(path)
                    } else if let Some(selected) = selected {
                        Some(selected.clone())
                    } else if path.is_dir() {
                        Some(path)
                    } else {
                        anyhow::bail!(
                            "Folder not found: {}. Enter an existing path, or ~ for home.",
                            path.display()
                        );
                    }
                };
                return Ok(path.map(ProjectSelection::Folder));
            }
            KeyCode::Up
            | KeyCode::Down
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Home
            | KeyCode::End => {
                let count = self.row_count();
                navigate(key, &mut self.selected, count);
            }
            KeyCode::PageDown => {
                let (first, height) = self.viewport.get();
                let count = self.row_count();
                self.selected = (self.selected + height).min(count.saturating_sub(1));
                self.viewport
                    .set(((first + height).min(count.saturating_sub(height)), height));
            }
            KeyCode::PageUp => {
                let (first, height) = self.viewport.get();
                self.selected = self.selected.saturating_sub(height);
                self.viewport.set((first.saturating_sub(height), height));
            }
            _ => {
                let previous_len = self.input.len();
                edit_input(key, &mut self.input, 4096);
                if self.input.len() != previous_len {
                    self.filter();
                }
            }
        }
        Ok(None)
    }
}

pub struct SettingsDialog {
    pub dashboard: Option<crate::overview::Overview>,
    pub draft: Settings,
    pub selected: usize,
    pub path: PathBuf,
    pub error: Option<String>,
    pub(crate) pointer: NewTabPointer,
}

impl SettingsDialog {
    fn new(draft: Settings, path: PathBuf) -> Self {
        let selected = AgentKind::ALL_AGENTS
            .iter()
            .position(|&agent| agent == draft.default_agent())
            .unwrap_or(0);
        Self {
            dashboard: None,
            draft,
            selected,
            path,
            error: None,
            pointer: NewTabPointer::default(),
        }
    }

    fn mouse_key(&mut self, mouse: MouseEvent) -> Option<KeyCode> {
        self.pointer.list_key(
            mouse,
            &mut self.selected,
            AgentKind::ALL_AGENTS.len(),
            KeyCode::Char(' '),
        )
    }

    /// Returns true once the changes have been saved.
    fn key(&mut self, key: KeyEvent) -> bool {
        navigate(key, &mut self.selected, AgentKind::ALL_AGENTS.len());
        if key.kind != KeyEventKind::Press {
            return false;
        }
        let agent = AgentKind::ALL_AGENTS[self.selected];
        match key.code {
            KeyCode::Char(' ') => {
                if let Some(index) = self.draft.enabled.iter().position(|&item| item == agent) {
                    self.draft.enabled.remove(index);
                } else {
                    self.draft.enabled.push(agent);
                }
            }
            KeyCode::Char('d' | 'D') => {
                self.draft.enabled.retain(|&item| item != agent);
                self.draft.enabled.insert(0, agent);
            }
            KeyCode::Enter => match Settings::edit(&self.path, |settings, _| {
                settings.enabled.clone_from(&self.draft.enabled);
            }) {
                Ok(updated) => {
                    self.draft = updated;
                    return true;
                }
                Err(error) => self.error = Some(format!("{error:#}")),
            },
            _ => {}
        }
        false
    }
}

pub struct IntentDialog {
    pub input: String,
    pub error: Option<String>,
    pub loading: bool,
    pub pending: bool,
    pub ask_enabled: bool,
    stale: bool,
    worker: Option<std::thread::JoinHandle<()>>,
    request: u64,
    submitted: bool,
    targets: Vec<IntentTarget>,
    context: Arc<serde_json::Value>,
    conversation: Arc<Vec<serde_json::Value>>,
    cancel: Arc<AtomicBool>,
}

impl IntentDialog {
    pub fn editable(&self) -> bool {
        !self.pending && !self.submitted && !self.stale
    }

    pub fn question(&self) -> Option<&str> {
        self.conversation
            .iter()
            .rev()
            .find(|turn| turn["role"] == "assistant")
            .and_then(|turn| turn["content"].as_str())
    }
}

impl Drop for IntentDialog {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(serde::Serialize)]
pub struct IntentTarget {
    id: usize,
    kind: &'static str,
    name: String,
    /// Navigation uses this exact path; the interpreter sees a lossy copy.
    #[serde(serialize_with = "lossy_path")]
    path: PathBuf,
    branch: Option<String>,
}

pub const COMMANDS: &[(&str, IntentCommand)] = &[
    ("Open project folder", IntentCommand::OpenProject),
    ("Open existing worktree", IntentCommand::OpenWorktree),
    ("Switch project", IntentCommand::SwitchProject),
    ("New branch / worktree", IntentCommand::NewWorktree),
    ("New agent / shell session", IntentCommand::NewSession),
    ("Split side by side", IntentCommand::SplitVertical),
    ("Split top and bottom", IntentCommand::SplitHorizontal),
    ("Full width", IntentCommand::FullWidth),
    ("Balance pane sizes", IntentCommand::Balance),
    ("Swap split panes", IntentCommand::SwapPanes),
    ("Next pane needing attention", IntentCommand::NextAttention),
    ("Workspace overview", IntentCommand::Overview),
    ("Zoom / restore focused pane", IntentCommand::Zoom),
    ("Tile open panes / restore layout", IntentCommand::Tile),
    ("Rename focused pane", IntentCommand::Rename),
    ("Filter chats by device", IntentCommand::FilterChats),
    ("Move session to another device", IntentCommand::MoveSession),
    ("Toggle global resources", IntentCommand::Worktrees),
    ("Start project services (Compose)", IntentCommand::ComposeUp),
    (
        "Stop project services (Compose)",
        IntentCommand::ComposeDown,
    ),
    (
        "Project service status (Compose)",
        IntentCommand::ComposeStatus,
    ),
    ("Project service logs (Compose)", IntentCommand::ComposeLogs),
    ("Show Crit artifact locations", IntentCommand::Artifacts),
    #[cfg(target_os = "linux")]
    ("Request check environment", IntentCommand::RequestCheck),
    #[cfg(target_os = "linux")]
    ("Release check environment", IntentCommand::ReleaseCheck),
    #[cfg(target_os = "linux")]
    ("Rebuild check environment", IntentCommand::RebuildCheck),
    ("Check environment status", IntentCommand::CheckStatus),
    #[cfg(target_os = "linux")]
    ("Check environment logs", IntentCommand::CheckLogs),
    #[cfg(target_os = "linux")]
    ("Open preview endpoint", IntentCommand::Preview),
    ("Close worktree tab", IntentCommand::CloseWorktree),
    ("Close agent / shell session", IntentCommand::CloseSession),
    (
        "Remove worktree (clean only)",
        IntentCommand::RemoveWorktree,
    ),
    ("Toggle pane key routing", IntentCommand::ToggleNative),
    ("Find in pane scrollback", IntentCommand::Find),
    ("Agent settings (/setting)", IntentCommand::Settings),
    ("New tab", IntentCommand::NewTab),
    ("Ask Crit", IntentCommand::AskCrit),
    (
        "Toggle background priority for new agents",
        IntentCommand::ToggleAgentPriority,
    ),
    ("Exit Crit", IntentCommand::Quit),
];

pub struct CommandPalette {
    target: Option<OverviewTarget>,
    pub dashboard: Option<crate::overview::Overview>,
    pub request: u64,
    pub revision: u64,
    pub query: String,
    pub matches: Vec<(&'static str, IntentCommand)>,
    pub selected: usize,
    pub(crate) pointer: NewTabPointer,
}

impl CommandPalette {
    fn new(request: u64) -> Self {
        Self {
            target: None,
            dashboard: None,
            request,
            revision: 0,
            query: String::new(),
            matches: COMMANDS.to_vec(),
            selected: 0,
            pointer: NewTabPointer::default(),
        }
    }

    fn edit(&mut self, edit: impl FnOnce(&mut String)) {
        let previous = self.query.len();
        edit(&mut self.query);
        if previous == self.query.len() {
            return;
        }
        self.filter();
    }

    fn filter(&mut self) {
        let query = self.query.to_ascii_lowercase();
        self.pointer.invalidate();
        self.matches.clear();
        self.matches
            .extend(COMMANDS.iter().copied().filter(|(label, _)| {
                let label = label.to_ascii_lowercase();
                query.split_whitespace().all(|word| label.contains(word))
            }));
        self.selected = 0;
    }
}

#[derive(Clone)]
pub enum AgentTarget {
    OpenProject {
        path: PathBuf,
    },
    NewWorktree {
        repository: worktree::Repository,
        branch: String,
        split: Option<LayoutMode>,
    },
    Checkout {
        project: PathBuf,
        tree: Worktree,
    },
    Session {
        workspace: u64,
        session: Option<u64>,
    },
}

pub enum NavigationRetry {
    Intent(IntentDialog),
    Folder(ProjectPicker),
}

pub enum Modal {
    Overview(crate::overview::Overview),
    ChatMenu(ChatMenu),
    Cleanup(Cleanup),
    StopService(StopService),
    Rename {
        target: OverviewTarget,
        input: String,
        request: u64,
        back: Option<crate::overview::Overview>,
    },
    CloseGroup {
        empty_tabs: Vec<u64>,
        sessions: Vec<u64>,
        viewers: Vec<offload::ViewerClose>,
        name: String,
        back: Option<crate::overview::Overview>,
    },
    ClosingView {
        session: u64,
        owner: String,
    },
    Settings(SettingsDialog),
    Intent(IntentDialog),
    Commands(CommandPalette),
    Find(crate::find::Find),
    NewTab(NewTabPicker),
    OpenProject(ProjectPicker),
    Loading {
        request: u64,
        message: &'static str,
        retry: Option<NavigationRetry>,
    },
    SwitchProject {
        selected: usize,
    },
    NewWorktree {
        input: String,
        request: u64,
        /// When set, the created worktree opens as the second pane of this layout.
        split: Option<LayoutMode>,
        repository: worktree::Repository,
    },
    ChooseAgent {
        choices: Vec<AgentKind>,
        selected: usize,
        target: AgentTarget,
        /// Keep the location form so a failed open can be edited without losing its input.
        folder: Option<ProjectPicker>,
    },
    OpenWorktree {
        trees: Vec<Worktree>,
        selected: usize,
        agent: Option<AgentKind>,
        project: PathBuf,
    },
    Split {
        layout: LayoutMode,
        selected: usize,
        pointer: NewTabPointer,
    },
    Preview {
        urls: Vec<(String, String)>,
        selected: usize,
    },
    MoveJob(MoveJob),
    Confirm(Confirm),
    Removal {
        tree: String,
        confirm: Confirm,
        error: Option<String>,
    },
}

impl Modal {
    fn picker_pointer(&self) -> Option<&NewTabPointer> {
        match self {
            Self::NewTab(picker) => Some(&picker.pointer),
            Self::OpenProject(picker) => Some(&picker.pointer),
            Self::Split { pointer, .. } => Some(pointer),
            Self::Settings(dialog) => Some(&dialog.pointer),
            Self::Commands(palette) => Some(&palette.pointer),
            Self::MoveJob(job) => Some(&job.pointer),
            Self::Confirm(Confirm::Quit(pointer) | Confirm::Fetch { pointer, .. }) => Some(pointer),
            _ => None,
        }
    }

    fn picker_mouse_key(&mut self, mouse: MouseEvent) -> Option<KeyCode> {
        match self {
            Self::NewTab(picker) => picker.mouse_key(mouse),
            Self::OpenProject(picker) => picker.mouse_key(mouse),
            Self::Split {
                pointer, selected, ..
            } => pointer.list_key(mouse, selected, 2, KeyCode::Enter),
            Self::Settings(dialog) => dialog.mouse_key(mouse),
            Self::MoveJob(job) => {
                job.pointer
                    .list_key(mouse, &mut job.selected, job.hosts.len(), KeyCode::Null)
            }
            Self::Confirm(Confirm::Quit(pointer) | Confirm::Fetch { pointer, .. }) => {
                pointer.mouse_key(mouse, |_| None).map(|key| match key {
                    KeyCode::Enter => KeyCode::Char('y'),
                    other => other,
                })
            }
            Self::Commands(palette) => palette.pointer.list_key(
                mouse,
                &mut palette.selected,
                palette.matches.len(),
                KeyCode::Enter,
            ),
            _ => None,
        }
    }
}

/// A terminal split belongs to these sessions, not whichever tab is currently focused.
#[derive(Clone, Copy)]
pub struct TerminalSplit {
    pub primary: u64,
    pub secondary: u64,
    pub layout: LayoutMode,
    pub split_ratio: u16,
    pub height_ratio: u16,
}
impl TerminalSplit {
    fn contains(self, session: u64) -> bool {
        self.primary == session || self.secondary == session
    }
}

pub struct Workspace {
    /// Identity of this open tab, including distinct tabs for the same plain folder.
    pub instance: u64,
    pub services: ServiceInventory,
    pub custom_name: Option<String>,
    pub tree: Worktree,
    pub source: Option<PathBuf>,
    pub sessions: Vec<Session>,
    pub terminal_splits: Vec<TerminalSplit>,
    pub selected: usize,
    pub removing: bool,
}
impl Workspace {
    fn new(tree: Worktree) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            instance: NEXT.fetch_add(1, Ordering::Relaxed),
            services: ServiceInventory::default(),
            custom_name: None,
            tree,
            source: None,
            sessions: Vec::new(),
            terminal_splits: Vec::new(),
            selected: 0,
            removing: false,
        }
    }
    pub fn label(&self) -> &str {
        self.custom_name
            .as_deref()
            .unwrap_or_else(|| self.tree.label())
    }
}

pub struct Pane {
    pub workspace: usize,
    pub session: usize,
    pub secondary: bool,
    pub area: Rect,
    pub body: Rect,
    pub scrollbar: Option<Scrollbar>,
    pub(crate) viewer_controls: Option<ViewerControls>,
}

#[derive(Clone, Copy)]
pub(crate) struct ViewerControls {
    pub session: u64,
    pub reconnect: Rect,
    pub close: Rect,
}

impl ViewerControls {
    fn hit(self, column: u16, row: u16) -> Option<(u64, ViewerAction)> {
        let at = (column, row).into();
        if self.close.contains(at) {
            Some((self.session, ViewerAction::Close))
        } else if self.reconnect.contains(at) {
            Some((self.session, ViewerAction::Reconnect))
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
struct MouseCapture {
    session: u64,
    body: Rect,
    /// The last event forwarded to the application, for a release if the window loses focus.
    last: MouseEvent,
}

#[derive(Clone, Copy)]
pub struct Scrollbar {
    pub track: Rect,
    pub thumb: Rect,
    pub max_offset: usize,
}

impl Scrollbar {
    /// A full-width terminal shares its outer column with the scroll thumb. Text,
    /// wide characters, links and application colours keep ownership of their cells.
    pub fn has_space(
        self,
        screen: &vt100::Screen,
        body: Rect,
        row: u16,
        session: &Session,
    ) -> bool {
        if self.track.x >= body.right() {
            return true;
        }
        session.with_view_screen(screen, |shown| {
            shown
                .cell(row - body.y, self.track.x - body.x)
                .is_none_or(|cell| {
                    !cell.has_contents()
                        && !cell.is_wide_continuation()
                        && cell.bgcolor() == vt100::Color::Default
                        && !cell.inverse()
                        && !cell.underline()
                        && cell.hyperlink().is_none()
                })
        })
    }

    fn offset_at(self, row: u16, grab: u16) -> usize {
        let travel = self.track.height.saturating_sub(self.thumb.height);
        let position = row
            .saturating_sub(self.track.y)
            .saturating_sub(grab)
            .min(travel);
        self.max_offset - self.max_offset * usize::from(position) / usize::from(travel.max(1))
    }
}

#[derive(Clone, Copy)]
pub struct SplitDivider {
    pub cut: crate::tiles::Cut,
    pub track: Rect,
    pub handle: Rect,
    pub origin: u16,
    pub span: u16,
}

impl SplitDivider {
    fn hit(self, column: u16, row: u16, panes: &[Pane]) -> bool {
        let point = (column, row).into();
        if self.track.contains(point) || self.handle.contains(point) {
            return true;
        }
        self.cut.axis == crate::tiles::Axis::Columns
            && column == self.handle.x
            && (self.track.y..self.track.bottom()).contains(&row)
            && !panes
                .iter()
                .any(|pane| pane.scrollbar.is_some_and(|s| s.track.contains(point)))
    }
}

#[derive(Clone, Copy)]
pub struct SplitDrag {
    pub cut: crate::tiles::Cut,
    /// Offset from the pressed cell to the stroke itself.
    offset: u16,
}

/// A workspace's independently selectable layout. Paired terminals share a view.
pub struct WorkspaceView {
    pub project: Option<usize>,
    pub order: u64,
    pub workspace: usize,
    pub session: Option<usize>,
    pub peer: Option<usize>,
    pub title: String,
    pub short_title: Option<String>,
    pub suffix_start: Option<usize>,
    pub show_suffix_only: bool,
    pub title_width: usize,
}

impl WorkspaceView {
    pub fn contains(&self, session: usize) -> bool {
        self.session.is_none() || self.session == Some(session) || self.peer == Some(session)
    }

    pub fn suffix(&self) -> Option<&str> {
        self.suffix_start.map(|start| &self.title[start..])
    }

    pub fn caption(&self) -> &str {
        if self.show_suffix_only
            && let Some(suffix) = self.suffix()
        {
            return suffix;
        }
        &self.title
    }

    pub fn label(&self) -> &str {
        self.short_title
            .as_deref()
            .unwrap_or_else(|| self.caption())
    }
}

/// A visible tab. Its target stays tied to the frame that received the click.
pub struct TabHit {
    pub area: Rect,
    pub view: usize,
    pub overflow: Option<(bool, usize)>,
    pub compact: bool,
    pub abbreviated: bool,
    pub active: bool,
    pub session: Option<usize>,
    pub project: Option<usize>,
    pub workspace: usize,
}

/// The F2 sidebar listing resources across the workspace. It is driven by the mouse;
/// keyboard focus stays in the terminal, and nothing about it is saved with the workspace.
#[derive(Default)]
pub struct WorktreePane {
    /// First logical global row; `ui::draw` clamps it to the rows that fit.
    pub scroll: usize,
    /// Last reachable first row for the most recently drawn viewport.
    pub max_scroll: Option<usize>,
}

/// A click in the sidebar: project identities are stable opening orders, not saved slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeHitAction {
    Open { project: u64, tree: usize },
    Remove { project: u64, tree: usize },
    Session(u64),
    Project(u64),
    ScrollTo(usize),
    Close,
}

/// A clickable cell of the worktree pane, staged by `ui::draw`.
pub struct WorktreeHit {
    pub area: Rect,
    pub action: WorktreeHitAction,
}

pub struct Project {
    pub custom_name: bool,
    pub repository: Option<worktree::Repository>,
    pub name: String,
    pub workspaces: Vec<Workspace>,
    /// Every checkout Git lists for the repository, opened or not, in Git's order; empty outside
    /// Git. The metadata poll keeps it current, and the worktree pane shows it.
    pub trees: Vec<Worktree>,
    pub active: usize,
    pub secondary: Option<usize>,
    /// Independent session in the second pane when both panes share a workspace.
    pub secondary_session: Option<usize>,
    pub tiled: bool,
    pub focus_secondary: bool,
    pub layout: LayoutMode,
    pub split_ratio: u16,
    pub height_ratio: u16,
    pub grid_sizes: crate::tiles::GridSizes,
    /// Opening sequence; the tab bar lists projects in this order regardless
    /// of which one is current. `App::saved_projects` stays sorted by it.
    pub order: u64,
}
impl Project {
    fn main_checkout(&self) -> Option<&Path> {
        self.trees
            .iter()
            .find(|tree| tree.is_main && tree.is_checkout())
            .map(|tree| tree.path.as_path())
    }

    /// Any folder: a Git checkout when present, otherwise an ordinary workspace.
    fn open(path: &Path) -> Result<Self> {
        let path = folder(path)?;
        let repository = worktree::discover_optional(&path)?;
        Self::from_folder(path, repository)
    }

    fn from_folder(path: PathBuf, repository: Option<worktree::Repository>) -> Result<Self> {
        match repository {
            Some(repository) => Self::from_repository(path, repository),
            None => Ok(Self::terminal_folder(path)),
        }
    }

    fn from_repository(path: PathBuf, repository: worktree::Repository) -> Result<Self> {
        let trees = worktree::list(&repository)?;
        let active = trees
            .iter()
            .enumerate()
            .filter(|(_, tree)| path.starts_with(&tree.path))
            .max_by_key(|(_, tree)| tree.path.components().count())
            .map(|(index, _)| index)
            .context("folder is not inside a checked-out worktree")?;
        let name = project_name(&trees[0].path, &repository.common_dir);
        let tree = trees[active].clone();
        Ok(Self {
            custom_name: false,
            repository: Some(repository),
            name,
            workspaces: vec![Workspace::new(tree)],
            trees,
            active: 0,
            secondary: None,
            secondary_session: None,
            tiled: false,
            focus_secondary: false,
            layout: LayoutMode::Full,
            split_ratio: restore::default_split_ratio(),
            height_ratio: restore::default_split_ratio(),
            grid_sizes: Default::default(),
            order: 0,
        })
    }

    fn terminal(path: &Path) -> Result<Self> {
        Ok(Self::terminal_folder(folder(path)?))
    }

    fn terminal_folder(path: PathBuf) -> Self {
        let mut name = folder_name(&path);
        if name.is_empty() {
            name.push_str("Terminal");
        }
        let tree = Worktree {
            id: format!(
                "terminal:{}",
                worktree::digest(path.as_os_str().as_encoded_bytes())
            ),
            path,
            branch: String::new(),
            head: String::new(),
            is_main: false,
            locked: false,
            bare: false,
            prunable: false,
        };
        Self {
            custom_name: false,
            repository: None,
            name,
            workspaces: vec![Workspace::new(tree)],
            trees: Vec::new(),
            active: 0,
            secondary: None,
            secondary_session: None,
            tiled: false,
            focus_secondary: false,
            layout: LayoutMode::Full,
            split_ratio: restore::default_split_ratio(),
            height_ratio: restore::default_split_ratio(),
            grid_sizes: Default::default(),
            order: 0,
        }
    }

    pub fn path(&self) -> &Path {
        self.repository
            .as_ref()
            .map_or(&self.workspaces[0].tree.path, |repository| &repository.root)
    }

    fn common_dir(&self) -> Option<&Path> {
        self.repository
            .as_ref()
            .map(|repository| repository.common_dir.as_path())
    }

    /// Refresh each open checkout in place. A move can be followed by branch only
    /// when there is exactly one missing workspace and one available destination.
    /// Returns whether a visible workspace changed and whether saved paths changed.
    fn refresh_workspaces(&mut self, trees: &[Worktree], follow_moves: bool) -> (bool, bool) {
        let by_id: HashMap<_, _> = trees.iter().map(|tree| (tree.id.as_str(), tree)).collect();
        let mut updates: Vec<_> = self
            .workspaces
            .iter()
            .map(|workspace| {
                by_id
                    .get(workspace.tree.id.as_str())
                    .copied()
                    .filter(|tree| tree.path == workspace.tree.path)
            })
            .collect();
        if follow_moves && updates.iter().any(Option::is_none) {
            let mut missing = HashMap::new();
            let mut open = HashSet::new();
            for (index, workspace) in self.workspaces.iter().enumerate() {
                open.insert(workspace.tree.id.as_str());
                if updates[index].is_none() && !workspace.tree.branch.is_empty() {
                    missing
                        .entry(workspace.tree.branch.as_str())
                        .and_modify(|origin| *origin = None)
                        .or_insert(Some(index));
                }
            }
            let mut seen = HashSet::new();
            for tree in trees {
                if let Some(&Some(index)) = missing.get(tree.branch.as_str())
                    && tree.is_checkout()
                    && !open.contains(tree.id.as_str())
                    && !self.workspaces[index].removing
                {
                    // A second possible destination cancels the first.
                    updates[index] = seen.insert(index).then_some(tree);
                }
            }
        }
        let mut changed = false;
        let mut moved = HashMap::new();
        for (workspace, update) in self.workspaces.iter_mut().zip(updates) {
            if let Some(tree) = update
                && workspace.tree != *tree
            {
                if workspace.tree.path != tree.path {
                    workspace.services = ServiceInventory::default();
                    moved.insert(workspace.tree.path.clone(), tree.path.as_path());
                }
                workspace.tree.clone_from(tree);
                changed = true;
            }
        }
        if !moved.is_empty() {
            if let Some(repository) = &mut self.repository
                && let Some(path) = moved.get(&repository.root)
            {
                repository.root = path.to_path_buf();
            }
            for workspace in &mut self.workspaces {
                if let Some(source) = &mut workspace.source
                    && let Some(path) = moved.get(source)
                {
                    *source = path.to_path_buf();
                }
            }
        }
        (changed, !moved.is_empty())
    }

    fn same_project(&self, other: &Self) -> bool {
        match (self.common_dir(), other.common_dir()) {
            (Some(left), Some(right)) => left == right,
            (None, None) => self.path() == other.path(),
            _ => false,
        }
    }

    pub fn pane_session(&self, secondary: bool) -> usize {
        if secondary {
            if let Some(session) = self.secondary_session {
                return session;
            }
            return self.workspaces[self.secondary.unwrap_or(self.active)].selected;
        }
        self.workspaces[self.active].selected
    }

    pub(crate) fn terminal_split(&self) -> Option<TerminalSplit> {
        if self.layout == LayoutMode::Full || self.secondary != Some(self.active) {
            return None;
        }
        let workspace = self.workspaces.get(self.active)?;
        Some(TerminalSplit {
            primary: workspace.sessions.get(workspace.selected)?.id,
            secondary: workspace.sessions.get(self.secondary_session?)?.id,
            layout: self.layout,
            split_ratio: self.split_ratio,
            height_ratio: self.height_ratio,
        })
    }

    fn remember_terminal_split(&mut self) {
        let Some(split) = self.terminal_split() else {
            return;
        };
        let splits = &mut self.workspaces[self.active].terminal_splits;
        if let Some(saved) = splits
            .iter_mut()
            .find(|saved| saved.primary == split.primary && saved.secondary == split.secondary)
        {
            *saved = split;
        } else {
            splits
                .retain(|saved| !saved.contains(split.primary) && !saved.contains(split.secondary));
            splits.push(split);
        }
    }

    fn restore_terminal_split(&mut self, workspace: usize, session: usize) -> bool {
        let open = &self.workspaces[workspace];
        let Some(session) = open.sessions.get(session) else {
            return false;
        };
        let Some(split) = open
            .terminal_splits
            .iter()
            .find(|split| split.contains(session.id))
        else {
            return false;
        };
        let Some(primary) = open.sessions.iter().position(|s| s.id == split.primary) else {
            return false;
        };
        let Some(secondary) = open.sessions.iter().position(|s| s.id == split.secondary) else {
            return false;
        };
        self.active = workspace;
        self.secondary = Some(workspace);
        self.secondary_session = Some(secondary);
        self.focus_secondary = session.id == split.secondary;
        self.layout = split.layout;
        self.split_ratio = split.split_ratio;
        self.height_ratio = split.height_ratio;
        self.workspaces[workspace].selected = primary;
        true
    }

    fn show_full(&mut self, workspace: usize, session: usize) {
        self.active = workspace;
        self.workspaces[workspace].selected = session;
        self.layout = LayoutMode::Full;
        self.secondary = None;
        self.secondary_session = None;
        self.focus_secondary = false;
    }

    fn close_workspace(&mut self, index: usize) {
        // Closing the focused primary leaves its visible peer, not the next tab in order.
        let promoted = self
            .secondary
            .filter(|&s| index == self.active && s != index);
        self.workspaces.remove(index);
        if let Some(peer) = promoted {
            self.active = peer - usize::from(peer > index);
            self.secondary = None;
        } else {
            self.active = if self.active > index {
                self.active - 1
            } else {
                self.active.min(self.workspaces.len().saturating_sub(1))
            };
            self.secondary = self.secondary.and_then(|s| {
                if s == index {
                    None
                } else {
                    Some(if s > index { s - 1 } else { s })
                }
            });
        }
        if self.secondary.is_none()
            || (self.secondary == Some(self.active) && self.secondary_session.is_none())
        {
            self.layout = LayoutMode::Full;
            self.secondary = None;
            self.secondary_session = None;
            self.focus_secondary = false;
        }
    }

    /// Removes session `session` of workspace `workspace`, as Kitty closes a window. A split
    /// that showed it beside another session of the same workspace leaves that session the full
    /// width, and the focus. A workspace that had it selected selects the nearest remaining
    /// session in its place, so a split of two workspaces stays split. The workspace can be
    /// left without sessions: closing its tab is up to the caller.
    fn remove_session(&mut self, workspace: usize, session: usize) {
        // The other pane, when both show sessions of this workspace and one of them is this one.
        let peer = self
            .secondary_session
            .filter(|_| self.layout != LayoutMode::Full && workspace == self.active)
            .and_then(|shared| {
                let primary = self.workspaces[workspace].selected;
                if session == primary {
                    Some(shared)
                } else if session == shared {
                    Some(primary)
                } else {
                    None
                }
            });
        let shift = |index: usize| index - usize::from(index > session);
        let open = &mut self.workspaces[workspace];
        let id = open.sessions[session].id;
        open.terminal_splits.retain(|split| !split.contains(id));
        open.sessions.remove(session);
        if let Some(peer) = peer {
            open.selected = shift(peer);
            self.layout = LayoutMode::Full;
            self.secondary = None;
            self.secondary_session = None;
            self.focus_secondary = false;
            return;
        }
        open.selected = if open.selected == session {
            session.min(open.sessions.len().saturating_sub(1))
        } else {
            shift(open.selected)
        };
        if workspace == self.active {
            self.secondary_session = self.secondary_session.map(shift);
        }
    }
}

/// Exceptional diagnostics or an explicitly requested result. Never reserves terminal rows.
pub struct Alert {
    pub title: &'static str,
    pub text: String,
}

pub struct App {
    pub project: Project,
    pub saved_projects: Vec<Project>,
    pub checks: Vec<checks::View>,
    pub native_keys: bool,
    clipboard: clipboard::Clipboard,
    pub unsaved_window: bool,
    pub overview_sidebar: bool,
    pub overview_sizes: crate::overview::Sizes,
    pub(crate) remote_jobs: Vec<crate::overview::RemoteJob>,
    link: Option<WindowLink>,
    link_ids: LinkIds,
    /// Requests this window made of paired devices, until their answers.
    link_requests: HashMap<link::RequestId, offload::Pending>,
    /// Checkouts on their way to a paired device, by the request that started each.
    link_transfers: HashMap<u64, offload::Transfer>,
    /// Projects that open because a paired device asked for a job in them.
    link_opens: HashMap<u64, offload::Opening>,
    pub resource_width: Option<u16>,
    /// Prefer interactive workloads when an agent launched by this window competes for CPU.
    pub background_agents: bool,
    pub modal: Option<Modal>,
    pub alert: Option<Alert>,
    pub panes: Vec<Pane>,
    /// The `(workspace, session)` of each pane the next frame draws, as `ui::resize_sessions`
    /// last sized them. `panes` is only what the last frame drew, and empty after a layout change.
    pub next_panes: Vec<(usize, usize)>,
    /// Stable IDs of the panes whose local dimensions participated in the last layout.
    visible_sessions: Vec<u64>,
    scroll_drag: Option<(u64, u16)>,
    /// The session and pane body that received a forwarded press, until its release.
    mouse_capture: Option<MouseCapture>,
    pub split_dividers: Vec<SplitDivider>,
    pub split_drag: Option<SplitDrag>,
    pub selection: Option<Selection>,
    pub tab_hits: Vec<TabHit>,
    pub(crate) chat_strip: ChatStrip,
    pub tab_motion: ui::TabMotion,
    pub window_colors: Option<kitty::WindowColors>,
    colors_pending: bool,
    /// Independent terminal views in project opening order, rebuilt on navigation or metadata changes.
    pub tab_views: Vec<WorkspaceView>,
    pub chrome_hits: Vec<(Rect, Action)>,
    pub zoomed: bool,
    /// The worktree sidebar while it is open, even where the window is too narrow to draw it.
    pub worktree_pane: Option<WorktreePane>,
    /// Click cells of the worktree pane in the last frame (capacity reused across frames).
    pub worktree_hits: Vec<WorktreeHit>,
    /// Where the last frame drew the worktree pane; every mouse event inside it is the pane's.
    pub worktree_area: Option<Rect>,
    pub(crate) resources_drag: bool,
    pub(crate) dialogs: crate::dialog_size::DialogSizes,
    pub interaction_visible: bool,
    /// Whether the outer window has focus, as the terminal's focus reports (`?1004`) say. It
    /// starts out true for terminals without focus reports. Background pane output and Git
    /// polling slow down while tab activity continues on its normal clock.
    pub window_focused: bool,
    pub should_quit: bool,
    settings: Settings,
    settings_path: PathBuf,
    /// Parent for multi-step terminal tools launched in F4, until accepted or canceled.
    pub(crate) tool_dialog: Option<Box<crate::overview::Overview>>,
    agent_override: Option<AgentKind>,
    next_session: u64,
    next_request: u64,
    pending_creations: VecDeque<(PathBuf, String, Modal)>,
    pending_removals: HashMap<String, PathBuf>,
    service_jobs: HashSet<PathBuf>,
    state_dirty: bool,
    /// The snapshot last written, so unchanged state is not saved again.
    last_saved: Option<restore::Snapshot>,
    metadata_pending: bool,
    metadata_checked: Instant,
    socket: PathBuf,
    tx: SyncSender<Event>,
    jobs: SyncSender<Job>,
    outer_keys: OuterKeys,
    /// Where every pane keeps its scratch; `None` when no sandbox could be made.
    sandbox: Option<Sandbox>,
    /// A pass over the sandbox runs; its `Event::SandboxCleaned` clears this.
    sandbox_cleaning: bool,
    /// When the next pass over the sandbox is due.
    sandbox_due: Instant,
}

type LinkIds = HashMap<u64, PaneJob>;

#[derive(Default)]
struct PaneJob {
    id: Option<link::JobId>,
    work: bool,
    /// A restored agent can have started in a different repository from its workspace.
    external_checkout: Option<PathBuf>,
    reporting_group: Option<libc::pid_t>,
    /// Exact chat of the stopped supervisor while its checkpoint travels.
    paused_resume: Option<String>,
    seen: bool,
}

impl PaneJob {
    fn checkout<'a>(
        &'a mut self,
        project: &'a Project,
        workspace: &Workspace,
        pane: &'a Session,
    ) -> Result<&'a Path> {
        if pane.launch_cwd == workspace.tree.path {
            return Ok(project.main_checkout().unwrap_or(&pane.launch_cwd));
        }
        if self.external_checkout.is_none() {
            let main = match worktree::discover_optional(&pane.launch_cwd)? {
                Some(repo) => worktree::list(&repo)?
                    .into_iter()
                    .find(|tree| tree.is_main && tree.is_checkout())
                    .map(|tree| tree.path),
                None => None,
            };
            self.external_checkout = Some(main.unwrap_or_else(|| pane.launch_cwd.clone()));
        }
        Ok(self.external_checkout.as_deref().unwrap())
    }
}

struct WindowLink {
    state_dir: Option<PathBuf>,
    /// Every enrolled window publishes, whether or not it owns the saved workspace.
    publisher: Option<link::Runtime>,
    /// The other device can receive its close acknowledgement before our last dialer exits.
    closing_view: Option<crate::terminal::ClosingView>,
    inventory: Vec<link::Published>,
    next_publish: Instant,
    publish_pending: bool,
    next_refresh: Instant,
    next_inbox: Instant,
    owns_workspace: bool,
    /// Incoming claims stay locked until the workspace saves their stable job IDs.
    settling: Vec<link::HandoffClaim>,
    handoffs: Option<link::PendingHandoffs>,
    preparing: Option<link::JobId>,
    retry_handoffs: HashMap<link::JobId, Instant>,
    drain: Option<offload::Drain>,
}

impl WindowLink {
    const PUBLISH_INTERVAL: Duration = Duration::from_secs(1);
    const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
    const INBOX_INTERVAL: Duration = Duration::from_secs(1);

    fn open(
        config_dir: &Path,
        state_dir: Option<PathBuf>,
        owns_workspace: bool,
        tx: &SyncSender<Event>,
        warnings: &mut Vec<String>,
    ) -> Self {
        let publisher = state_dir.as_deref().and_then(|state| {
            let tx = tx.clone();
            match link::Runtime::start(config_dir, state, owns_workspace, move || {
                let _ = tx.try_send(Event::LinkedJobsChanged);
            }) {
                Ok(publisher) => publisher,
                Err(error) => {
                    warnings.push(format!("Linked jobs unavailable: {error:#}"));
                    None
                }
            }
        });
        let now = Instant::now();
        let handoffs = state_dir
            .as_ref()
            .map(|dir| link::PendingHandoffs::new(&link::Requests::new(config_dir, dir)));
        Self {
            handoffs,
            state_dir,
            publisher,
            closing_view: None,
            inventory: Vec::new(),
            next_publish: now,
            publish_pending: true,
            next_refresh: now,
            next_inbox: now,
            owns_workspace,
            settling: Vec::new(),
            preparing: None,
            retry_handoffs: HashMap::new(),
            drain: None,
        }
    }
}

fn published_state(is_agent: bool, reported: bool, state: &str) -> Option<link::JobState> {
    use link::JobState::*;
    if !is_agent && !reported {
        return None;
    }
    match state {
        "working" | "running" | "starting" => Some(Running),
        "input" | "blocked" | "error" => Some(Waiting),
        "idle" | "done" => Some(Idle),
        "unknown" if is_agent => Some(Idle),
        _ => None,
    }
}

fn job_description(label: Option<&str>, program: &str, project: &str, workspace: &str) -> String {
    let clean = |c: &char| !c.is_control();
    if let Some(label) = label {
        return label.chars().filter(clean).take(96).collect();
    }
    let (separator, suffix) = if workspace == project {
        ("", "")
    } else {
        (" / ", workspace)
    };
    program
        .chars()
        .chain(" · ".chars())
        .chain(project.chars())
        .chain(separator.chars())
        .chain(suffix.chars())
        .filter(clean)
        .take(96)
        .collect()
}

fn live_link_pane(pane: &Session) -> bool {
    pane.state != AgentState::Exited && pane.alive.load(Ordering::Acquire)
}

fn collect_link_jobs(
    project: &Project,
    ids: &mut LinkIds,
    work_profile: bool,
    work_checkouts: &mut link::WorkCheckouts,
    jobs: &mut Vec<link::Published>,
) -> Result<bool> {
    let mut assigned = false;
    // A checkout without a verifiable Git history is withheld until it can be classified.
    for workspace in &project.workspaces {
        let mut project_work = None;
        let label = workspace.label();
        for pane in &workspace.sessions {
            let mut existing = ids.get_mut(&pane.id);
            if let Some(job) = &mut existing {
                job.seen = true;
            }
            if !live_link_pane(pane) {
                continue;
            }
            let is_agent =
                AgentKind::from_kind(&pane.kind).is_some_and(|agent| agent != AgentKind::Shell);
            let reported = pane.kind == "shell"
                && (pane.program_status.is_some()
                    || existing.as_mut().is_some_and(|job| {
                        // A foreground agent's last report must not follow the shell prompt.
                        job.reporting_group = job.reporting_group.filter(|&group| {
                            pane.state != AgentState::Unknown
                                && pane.foreground_group() == Some(group)
                        });
                        job.reporting_group.is_some()
                    }));
            let Some(state) = published_state(is_agent, reported, ui::state_name(pane)) else {
                continue;
            };
            let job = match existing {
                Some(job) => job,
                None => ids.entry(pane.id).or_insert_with(|| PaneJob {
                    seen: true,
                    ..PaneJob::default()
                }),
            };
            let id = match &job.id {
                Some(id) => id.clone(),
                None => {
                    let id = link::JobId::random()?;
                    job.id = Some(id.clone());
                    assigned = true;
                    id
                }
            };
            let program = if pane.kind == "shell" {
                pane.program_status
                    .as_ref()
                    .and_then(|report| report.detail.app.as_deref())
                    .unwrap_or(&pane.kind)
            } else {
                &pane.kind
            };
            if !job.work {
                let workspace_work = *project_work.get_or_insert_with(|| {
                    if work_profile {
                        Some(true)
                    } else {
                        work_checkouts
                            .classify(project.main_checkout().unwrap_or(&workspace.tree.path))
                    }
                });
                let actual_work = if workspace_work != Some(true)
                    && work_checkouts.has_marked()
                    && pane.launch_cwd != workspace.tree.path
                {
                    job.checkout(project, workspace, pane)
                        .ok()
                        .and_then(|path| work_checkouts.classify(path))
                } else {
                    Some(false)
                };
                job.work = workspace_work == Some(true) || actual_work == Some(true);
                if !job.work && (workspace_work.is_none() || actual_work.is_none()) {
                    continue;
                }
            }
            jobs.push(link::Published {
                id,
                state,
                work: job.work,
                description: Some(job_description(
                    pane.label.as_deref(),
                    program,
                    &project.name,
                    label,
                )),
            });
        }
    }
    Ok(assigned)
}

fn remote_rows(peers: Vec<link::PeerView>) -> Vec<crate::overview::RemoteJob> {
    peers
        .into_iter()
        .flat_map(|peer| {
            peer.jobs
                .into_iter()
                .map(move |job| crate::overview::RemoteJob {
                    device: peer.device.clone(),
                    id: job.id.to_string(),
                    owner: peer.label.clone(),
                    reachable: peer.reachable,
                    state: job.state,
                    work: job.work,
                    description: job.description,
                })
        })
        .collect()
}

enum Job {
    ReadWindowColors,
    OpenProject {
        request: u64,
        path: PathBuf,
        agent: Option<AgentKind>,
        fresh_tab: bool,
    },
    IntentTargets {
        request: u64,
        base: PathBuf,
        repository: Option<worktree::Repository>,
        known_projects: Vec<PathBuf>,
    },
    Projects {
        request: u64,
        base: PathBuf,
    },
    Create {
        repository: worktree::Repository,
        branch: String,
        base: Option<String>,
        agent: Option<AgentKind>,
        split: Option<LayoutMode>,
    },
    List {
        request: u64,
        repository: worktree::Repository,
        agent: Option<AgentKind>,
    },
    RefreshMetadata(Vec<worktree::Repository>),
    Check {
        tree: Worktree,
        operation: CheckOperation,
        owner: Option<checks::Owner>,
        source: Option<PathBuf>,
    },
    Remove {
        repository: worktree::Repository,
        tree: Worktree,
    },
    /// One pass over the sandbox, keeping the workspaces open in this window.
    CleanSandbox {
        open: Vec<PathBuf>,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOperation {
    Request,
    Release,
    Rebuild,
    Status,
}

/// Open projects in opening order, pairing each with its `saved_projects`
/// index (`None` for the current project). Relies on `saved` being sorted.
pub fn project_slots<'a>(
    current: &'a Project,
    saved: &'a [Project],
) -> impl DoubleEndedIterator<Item = (Option<usize>, &'a Project)> {
    let position = saved.partition_point(|project| project.order < current.order);
    (0..=saved.len()).map(move |slot| match slot.cmp(&position) {
        std::cmp::Ordering::Less => (Some(slot), &saved[slot]),
        std::cmp::Ordering::Equal => (None, current),
        std::cmp::Ordering::Greater => (Some(slot - 1), &saved[slot - 1]),
    })
}

/// Compose status for an explicitly requested result dialog:
/// `+` running, `~` still starting, `-` finished with exit code 0, `!` failing.
fn environment_summary(label: &str, environment: &compose::Environment) -> String {
    let mut summary = format!("{label}: ");
    if environment.services.is_empty() {
        summary.push_str("stack stopped");
    }
    for (index, service) in environment.services.iter().enumerate() {
        let marker = match (service.state.as_str(), service.health.as_str()) {
            ("running", "" | "healthy") => "+ ",
            ("running", "starting") => "~ ",
            ("exited", _) if service.exit_code == 0 => "- ",
            _ => "! ",
        };
        if index > 0 {
            summary.push_str(" · ");
        }
        summary.push_str(marker);
        summary.push_str(&service.name);
        for port in &service.ports {
            let _ = write!(summary, " :{}", port.host);
        }
    }
    summary
}

impl App {
    fn set_link_peers(&mut self, peers: Vec<link::PeerView>) -> bool {
        let devices_changed = self.chat_strip.set_peers(&peers);
        let mut jobs = remote_rows(peers);
        jobs.sort_unstable_by(|left, right| {
            (&left.owner, &left.id).cmp(&(&right.owner, &right.id))
        });
        if !devices_changed && jobs == self.remote_jobs {
            return false;
        }
        self.remote_jobs = jobs;
        self.track_viewer_inventory();
        self.refresh_chat_menu(devices_changed);
        self.tab_views.clear();
        self.tab_hits.clear();
        self.chat_strip.hits.clear();
        self.reconcile_overview_jobs();
        true
    }

    pub(crate) fn local_link_jobs(&self) -> &[link::Published] {
        self.link.as_ref().map_or(&[], |window| &window.inventory)
    }

    pub(crate) fn local_job_session(&self, id: &link::JobId) -> Option<u64> {
        self.link_ids
            .iter()
            .find_map(|(&session, pane)| (pane.id.as_ref() == Some(id)).then_some(session))
    }

    fn refresh_link_jobs(&mut self) -> bool {
        let Some(window) = &mut self.link else {
            return false;
        };
        window.next_refresh = Instant::now() + WindowLink::REFRESH_INTERVAL;
        let config_dir = self.settings_path.parent().unwrap();
        let Some(state_dir) = &window.state_dir else {
            return false;
        };
        match link::view(config_dir, state_dir, SystemTime::now()) {
            Ok(peers) => self.set_link_peers(peers),
            Err(_) => false,
        }
    }

    fn publish_link_jobs(&mut self) -> Result<bool> {
        let Some(window) = &mut self.link else {
            return Ok(false);
        };
        let now = Instant::now();
        if now < window.next_publish {
            // Coalesce changes from this event into one follow-up publication.
            window.publish_pending = true;
            return Ok(false);
        }
        window.next_publish = now + WindowLink::PUBLISH_INTERVAL;
        let work_profile = window.publisher.as_ref().is_some_and(link::Runtime::work);
        let mut unlinked = link::WorkCheckouts::default();
        let work_checkouts = match &mut window.publisher {
            Some(publisher) => publisher.work_checkouts()?,
            None => &mut unlinked,
        };
        let mut jobs = Vec::new();
        for project in std::iter::once(&self.project).chain(&self.saved_projects) {
            self.state_dirty |= collect_link_jobs(
                project,
                &mut self.link_ids,
                work_profile,
                work_checkouts,
                &mut jobs,
            )?;
        }
        self.link_ids.retain(|_, job| std::mem::take(&mut job.seen));
        if let Some(publisher) = &mut window.publisher {
            publisher.publish(jobs)?;
            let Some(inventory) = publisher.refresh_inventory()? else {
                return Ok(false);
            };
            jobs = inventory;
        } else {
            jobs.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        }
        // A shell-only window outside a linked profile can sleep until its next event.
        window.publish_pending = window.publisher.is_some() || !jobs.is_empty();
        let changed = window.inventory != jobs;
        if changed {
            window.inventory = jobs;
            self.refresh_chat_menu(false);
            self.tab_views.clear();
            self.reconcile_overview_jobs();
        }
        Ok(changed)
    }

    fn finish_link(&mut self) -> Result<()> {
        let Some(window) = &mut self.link else {
            return Ok(());
        };
        let Some(runtime) = &mut window.publisher else {
            return Ok(());
        };
        // Closing the last pane can quit before the next scheduled publication.
        // Remove departures without regenerating jobs still open at shutdown.
        let remaining: HashSet<_> = std::iter::once(&self.project)
            .chain(&self.saved_projects)
            .flat_map(|project| &project.workspaces)
            .flat_map(|workspace| &workspace.sessions)
            .filter(|pane| live_link_pane(pane))
            .filter_map(|pane| self.link_ids.get(&pane.id)?.id.as_ref())
            .collect();
        runtime.retain_published(|job| remaining.contains(&job.id))
    }

    fn maintain_link(&mut self) -> bool {
        let mut changed = match self.publish_link_jobs() {
            Ok(changed) => changed,
            Err(error) => {
                self.link.as_mut().unwrap().publisher = None;
                self.show_error(format!("Could not publish linked jobs: {error:#}"));
                true
            }
        };
        changed |= self.poll_link_requests();
        if self.should_quit {
            return true;
        }
        if self.link.as_ref().is_some_and(|window| {
            window.publisher.is_some() && Instant::now() >= window.next_refresh
        }) {
            changed |= self.refresh_link_jobs();
        }
        for session in std::mem::take(&mut self.chat_strip.closed_viewers) {
            self.finish_viewer_close(session, Ok(()));
            changed = true;
        }
        changed |= self.focus_available_tab();
        changed
    }

    pub fn check_status(&self) -> Option<&checks::View> {
        let project = self.project.common_dir()?;
        self.checks.iter().find(|view| view.project == project)
    }

    /// How often Git is polled for the open repositories' worktrees and branches while the
    /// window has focus, so that a branch switched in another terminal shows within a second.
    const METADATA_INTERVAL: Duration = Duration::from_secs(1);
    /// How often it is polled while the window has no focus, when few look: a tenth of the
    /// wake-ups and Git checks. Focus coming back polls at once.
    const UNFOCUSED_METADATA_INTERVAL: Duration = Duration::from_secs(10);
    /// An agent that ends successfully within this long of starting stays open, as a failed one
    /// does, rather than closing like a Kitty window: it most likely never got going (a tool that
    /// refuses to run can still exit 0), and closing it could end Crit before anyone saw why.
    const AGENT_STARTUP: Duration = Duration::from_secs(1);
    /// How often a window cleans the sandbox after its pass at startup.
    const SANDBOX_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

    /// How long after a Git poll the next one is due, as the window's focus has it.
    fn metadata_interval(&self) -> Duration {
        if self.window_focused {
            Self::METADATA_INTERVAL
        } else {
            Self::UNFOCUSED_METADATA_INTERVAL
        }
    }

    /// Idle terminals wake for actual scheduled work. An in-flight job posts an event
    /// on completion, and a window containing only plain folders has no Git poll.
    fn maintenance_deadline(&self) -> Option<Instant> {
        let poll = (!self.metadata_pending
            && (self.project.repository.is_some()
                || self
                    .saved_projects
                    .iter()
                    .any(|project| project.repository.is_some())))
        .then(|| self.metadata_checked + self.metadata_interval());
        let clean = (self.sandbox.is_some() && !self.sandbox_cleaning).then_some(self.sandbox_due);
        let publish = self
            .link
            .as_ref()
            .filter(|window| window.publish_pending)
            .map(|window| window.next_publish);
        let refresh = self
            .link
            .as_ref()
            .filter(|window| window.publisher.is_some())
            .map(|window| window.next_refresh);
        let inbox = self
            .link
            .as_ref()
            .filter(|window| window.publisher.is_some() || !self.link_requests.is_empty())
            .map(|window| window.next_inbox);
        poll.into_iter()
            .chain(clean)
            .chain(publish)
            .chain(refresh)
            .chain(inbox)
            .min()
    }

    /// Polls Git once `metadata_interval` has passed since the last poll.
    fn refresh_metadata(&mut self) {
        if self.metadata_checked.elapsed() >= self.metadata_interval() {
            self.request_metadata();
        }
    }

    fn request_window_colors(&mut self) {
        if crossterm::style::Colored::ansi_color_disabled_memoized() {
            return;
        }
        #[cfg(target_os = "macos")]
        if crate::ghostty::is_outer_terminal() {
            self.window_colors = crate::ghostty::cached_colors();
            let _ = crate::ghostty::request_colors();
            return;
        }
        if !self.colors_pending {
            self.colors_pending = self.jobs.try_send(Job::ReadWindowColors).is_ok();
        }
    }

    /// Polls Git now, unless a poll is already running: its answer is as fresh.
    fn request_metadata(&mut self) {
        if self.metadata_pending {
            return;
        }
        self.metadata_checked = Instant::now();
        let repositories: Vec<_> = std::iter::once(&self.project)
            .chain(&self.saved_projects)
            .filter_map(|project| project.repository.clone())
            .collect();
        if !repositories.is_empty()
            && self
                .jobs
                .try_send(Job::RefreshMetadata(repositories))
                .is_ok()
        {
            self.metadata_pending = true;
        }
    }

    /// Queues a pass over the sandbox when one is due, at startup and then every
    /// `SANDBOX_INTERVAL`, and none is running.
    fn clean_sandbox(&mut self) {
        let Some(sandbox) = &self.sandbox else {
            return;
        };
        if self.sandbox_cleaning || Instant::now() < self.sandbox_due {
            return;
        }
        // Every workspace open in this window, in every project.
        let open: Vec<_> = std::iter::once(&self.project)
            .chain(&self.saved_projects)
            .flat_map(|project| &project.workspaces)
            .map(|workspace| workspace.tree.path.clone())
            .collect();
        sandbox.retain_open(&open);
        if self.jobs.try_send(Job::CleanSandbox { open }).is_ok() {
            self.sandbox_cleaning = true;
            self.sandbox_due = Instant::now() + Self::SANDBOX_INTERVAL;
        } else {
            // A busy worker must not make an already overdue timer spin the UI thread.
            self.sandbox_due = Instant::now() + Duration::from_secs(1);
        }
    }

    fn apply_metadata(&mut self, listings: Vec<(PathBuf, Vec<Worktree>)>) -> bool {
        self.metadata_pending = false;
        self.metadata_checked = Instant::now();
        if listings.is_empty() {
            return false;
        }
        let listings: HashMap<_, _> = listings.into_iter().collect();
        let mut changed = false;
        for project in std::iter::once(&mut self.project).chain(&mut self.saved_projects) {
            let Some(trees) = project.common_dir().and_then(|dir| listings.get(dir)) else {
                continue;
            };
            if project.trees != *trees {
                project.trees.clone_from(trees);
                self.worktree_hits.clear();
                changed |= self.worktree_pane.is_some();
                if let Some(Modal::Cleanup(cleanup)) = &mut self.modal {
                    changed |= cleanup.refresh(project);
                }
            }
            let (updated, moved) = project.refresh_workspaces(trees, true);
            if updated {
                self.tab_views.clear();
            }
            changed |= updated;
            self.state_dirty |= moved;
        }
        changed
    }

    fn workspace_changed(&mut self) {
        self.finish_resource_drag();
        let _ = self.release_mouse();
        self.zoomed = false;
        // Hit targets belong to the last frame, not the newly selected topology.
        self.panes.clear();
        self.scroll_drag = None;
        self.split_dividers.clear();
        self.split_drag = None;
        self.selection = None;
        self.tab_hits.clear();
        self.chat_strip.hits.clear();
        self.chat_strip.filter_hit = None;
        self.tab_views.clear();
        self.chrome_hits.clear();
        self.worktree_hits.clear();
        self.state_dirty = true;
    }

    /// Lets go of the split divider, if it is being dragged; returns whether it was.
    pub fn finish_split_drag(&mut self) -> bool {
        let dragging = self.split_drag.take().is_some();
        self.state_dirty |= dragging;
        dragging
    }

    /// Opens or closes the worktree pane. The terminal's width changes with it, so the last
    /// frame's hit targets are dropped; the pane is never saved, so no save is requested.
    fn set_worktree_pane(&mut self, open: bool) {
        if open == self.worktree_pane.is_some() {
            return;
        }
        self.worktree_pane = open.then(WorktreePane::default);
        self.worktree_area = None;
        let pending_save = self.state_dirty;
        self.workspace_changed();
        self.state_dirty = pending_save;
    }

    /// Lists a checkout Git just created or reported, ahead of the next metadata poll.
    fn note_tree(&mut self, project: &Path, tree: &Worktree) {
        if let Some(project) = std::iter::once(&mut self.project)
            .chain(&mut self.saved_projects)
            .find(|open| open.common_dir() == Some(project))
            && !project.trees.iter().any(|known| known.id == tree.id)
        {
            project.trees.push(tree.clone());
            self.worktree_hits.clear();
        }
    }

    /// A mouse event inside the worktree pane. None of it reaches a terminal.
    fn worktree_mouse(&mut self, mouse: crossterm::event::MouseEvent) -> Result<bool> {
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let Some(pane) = &mut self.worktree_pane else {
                    return Ok(false);
                };
                let scroll = if mouse.kind == MouseEventKind::ScrollUp {
                    pane.scroll.saturating_sub(1)
                } else {
                    pane.scroll
                        .saturating_add(1)
                        .min(pane.max_scroll.unwrap_or(usize::MAX))
                };
                let changed = scroll != pane.scroll;
                pane.scroll = scroll;
                Ok(changed)
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self
                    .worktree_hits
                    .iter()
                    .find(|hit| hit.area.contains((mouse.column, mouse.row).into()))
                    .map(|hit| hit.action);
                if let Some(action) = hit {
                    self.worktree_click(action)?;
                }
                Ok(hit.is_some())
            }
            _ => Ok(false),
        }
    }

    /// Resolve stable project/session identities at use time. Metadata changes discard
    /// rendered tree indices before another mouse event can use them.
    fn worktree_click(&mut self, action: WorktreeHitAction) -> Result<()> {
        match action {
            WorktreeHitAction::Close => self.set_worktree_pane(false),
            WorktreeHitAction::ScrollTo(first) => {
                if let Some(pane) = &mut self.worktree_pane {
                    pane.scroll = first;
                }
            }
            WorktreeHitAction::Session(id) => {
                let Some((slot, workspace, session)) = self.find_session(id) else {
                    return Ok(());
                };
                let project = match slot {
                    Some(slot) => &self.saved_projects[slot],
                    None => &self.project,
                };
                if !project.workspaces[workspace].sessions[session]
                    .alive
                    .load(Ordering::Acquire)
                {
                    return Ok(());
                }
                if let Some(slot) = slot {
                    self.swap_project(slot);
                }
                self.focus_workspace(workspace);
                self.select_session(session);
            }
            WorktreeHitAction::Project(order) => {
                let Some(slot) = self.project_slot(order) else {
                    return Ok(());
                };
                if let Some(slot) = slot {
                    self.swap_project(slot);
                }
                self.focus_workspace(self.project.active);
            }
            WorktreeHitAction::Open { project, tree }
            | WorktreeHitAction::Remove { project, tree } => {
                let Some(slot) = self.project_slot(project) else {
                    return Ok(());
                };
                let project = match slot {
                    Some(slot) => &self.saved_projects[slot],
                    None => &self.project,
                };
                let Some(tree) = project.trees.get(tree) else {
                    return Ok(());
                };
                if matches!(action, WorktreeHitAction::Open { .. }) {
                    if !tree.is_checkout() {
                        let message = if tree.prunable {
                            "This checkout is missing on disk; delete it or recreate the branch."
                        } else {
                            "A bare repository has no files to open."
                        };
                        self.show_error(message);
                        return Ok(());
                    }
                    let workspace = project.workspaces.iter().position(|workspace| {
                        workspace.tree.id == tree.id && workspace.tree.path == tree.path
                    });
                    if let Some(workspace) = workspace
                        && !project.workspaces[workspace].sessions.is_empty()
                    {
                        if let Some(slot) = slot {
                            self.swap_project(slot);
                        }
                        self.focus_workspace(workspace);
                    } else if let Some(repository) = &project.repository {
                        self.choose_agent(AgentTarget::Checkout {
                            project: repository.common_dir.clone(),
                            tree: tree.clone(),
                        })?;
                    }
                } else if tree.is_main || tree.bare {
                    self.show_error("The main checkout cannot be removed.");
                } else if tree.locked {
                    self.show_error("This worktree is locked.");
                } else {
                    let tree = tree.clone();
                    // Removal confirmation and completion use the current repository. Switch
                    // only the project, without selecting/starting any terminal.
                    if let Some(slot) = slot {
                        self.swap_project(slot);
                    }
                    self.modal = Some(Modal::Confirm(Confirm::RemoveWorktree { tree: Some(tree) }));
                }
            }
        }
        Ok(())
    }

    fn open_link(&self, uri: String) -> Result<()> {
        anyhow::ensure!(
            ["https://", "http://", "mailto:", "file://"]
                .iter()
                .any(|scheme| uri.starts_with(scheme))
                && !uri.chars().any(char::is_control),
            "Unsupported or invalid link target"
        );
        let tx = self.tx.clone();
        std::thread::Builder::new()
            .name("open-link".into())
            .spawn(move || {
                let opener = crate::platform::OPEN_URL;
                let result = std::process::Command::new(opener)
                    .arg(&uri)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                let error = match result {
                    Ok(status) if status.success() => return,
                    Ok(status) => format!("Opening link failed ({status}): {uri}"),
                    Err(error) => format!("Could not open link with {opener}: {error}"),
                };
                let _ = tx.send(Event::Error(error));
            })?;
        Ok(())
    }

    /// Sends a drag or release to the program that took the press, clamped to its pane body.
    fn forward_capture(
        &self,
        mouse: crossterm::event::MouseEvent,
        id: u64,
        body: Rect,
    ) -> Result<()> {
        // Focusing a tile invalidates its last-frame geometry immediately. The
        // application that received the press still owns its drag and release.
        if let Some((slot, workspace, index)) = self.find_session(id) {
            let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
            let session = &project.workspaces[workspace].sessions[index];
            let column = mouse.column.clamp(body.x, body.right() - 1) - body.x;
            let row = mouse.row.clamp(body.y, body.bottom() - 1) - body.y;
            session.mouse(mouse, column, row)?;
        }
        Ok(())
    }

    fn release_mouse(&mut self) -> Result<()> {
        if let Some(capture) = self.mouse_capture.take()
            && let MouseEventKind::Down(button) | MouseEventKind::Drag(button) = capture.last.kind
        {
            self.forward_capture(
                MouseEvent {
                    kind: MouseEventKind::Up(button),
                    ..capture.last
                },
                capture.session,
                capture.body,
            )?;
        }
        Ok(())
    }

    // A pointer-opened picker has keyboard focus even in pane-key mode.
    // Don't send its Enter, arrows or pasted text to the session behind it.
    fn passthrough_keys(&self) -> bool {
        self.native_keys && !matches!(self.modal, Some(Modal::ChatMenu(_)))
    }

    fn clipboard_target(&self) -> Option<ClipboardTarget> {
        if self.passthrough_keys() || self.modal.is_none() {
            return self
                .focused_session()
                .map(|s| ClipboardTarget::Session(s.id));
        }
        match self.modal.as_ref()? {
            Modal::Intent(dialog) if dialog.editable() => {
                Some(ClipboardTarget::Dialog(dialog.request))
            }
            Modal::Rename { request, .. } => Some(ClipboardTarget::Dialog(*request)),
            Modal::NewTab(picker) => picker.clipboard_request().map(ClipboardTarget::Dialog),
            Modal::OpenProject(picker) if !picker.pending => {
                Some(ClipboardTarget::Dialog(picker.request))
            }
            Modal::NewWorktree { request, .. } => Some(ClipboardTarget::Dialog(*request)),
            Modal::Commands(palette) => Some(ClipboardTarget::Dialog(palette.request)),
            Modal::Find(find) => Some(ClipboardTarget::Dialog(find.request)),
            _ => None,
        }
    }

    fn saved_session(
        &self,
        pane: &Session,
        workspace: &Path,
        process: Option<&integration::ForegroundAgent>,
    ) -> restore::SavedSession {
        use integration::ResumeUpdate;
        let kind = if pane.kind == "shell" {
            process
                .map(|p| p.kind)
                .filter(|kind| {
                    AgentKind::from_kind(kind).is_some_and(|agent| self.settings.allows(agent))
                })
                .unwrap_or("shell")
        } else {
            &pane.kind
        };
        let process = process.filter(|p| p.kind == kind);
        let cwd = process
            .and_then(|p| p.cwd.as_deref())
            .filter(|_| pane.kind == "shell")
            .unwrap_or(&pane.launch_cwd);
        let observed = process.map(|p| &p.resume);
        let resume = match kind {
            "codex" => {
                let selected = || match observed {
                    Some(ResumeUpdate::Selected(id)) => Some(id.clone()),
                    _ => None,
                };
                if cfg!(target_os = "macos") && pane.kind == "shell" {
                    // The foreground check captured the title and cwd from the same job.
                    selected()
                } else {
                    pane.codex_identity().or_else(selected)
                }
            }
            "gemini" => process
                .and_then(|p| crate::native_chat::gemini_identity(&self.socket, p.pid))
                .or_else(|| {
                    if pane.kind == "gemini" {
                        pane.resume.clone()
                    } else {
                        None
                    }
                }),
            "claude" => match observed {
                Some(ResumeUpdate::Selected(id)) => Some(id.clone()),
                Some(ResumeUpdate::Clear) => None,
                _ if pane.kind == "claude" => pane.resume.clone(),
                _ => None,
            },
            "omp" | "opencode" => pane.resume.clone(),
            _ => None,
        };
        let native = matches!(kind, "codex" | "claude" | "gemini");
        restore::SavedSession {
            label: pane.label.clone(),
            kind: kind.into(),
            resume: self
                .link_ids
                .get(&pane.id)
                .and_then(|job| job.paused_resume.clone())
                .or(resume),
            cwd: (native && cwd != workspace && cwd.is_absolute() && cwd.to_str().is_some())
                .then(|| cwd.to_owned()),
            job: self
                .link_ids
                .get(&pane.id)
                .and_then(|job| job.id.as_ref())
                .map(ToString::to_string),
        }
    }

    fn snapshot(&self) -> restore::Snapshot {
        self.snapshot_observing(|_, _, _, _| {})
    }

    fn snapshot_observing(
        &self,
        mut observe: impl FnMut(
            (usize, usize, usize),
            &Session,
            &restore::SavedSession,
            Option<&integration::ForegroundAgent>,
        ),
    ) -> restore::Snapshot {
        let foreground = integration::checkpoint_agents(
            std::iter::once(&self.project)
                .chain(&self.saved_projects)
                .flat_map(|project| &project.workspaces)
                .flat_map(|workspace| &workspace.sessions),
        );
        let mut active_project = 0;
        let projects = project_slots(&self.project, &self.saved_projects)
            // The snapshot stores UTF-8 paths. A project with a path that is not UTF-8 is not
            // saved, rather than making every later save fail.
            .filter(|(_, project)| {
                !project.workspaces.is_empty()
                    && project
                        .workspaces
                        .iter()
                        .all(|workspace| workspace.tree.path.to_str().is_some())
            })
            .enumerate()
            .map(|(index, (slot, project))| {
                let index_of_project = index;
                if slot.is_none() {
                    active_project = index;
                }
                let mut secondary_session = None;
                let workspaces = project
                    .workspaces
                    .iter()
                    .enumerate()
                    .map(|(workspace_index, workspace)| {
                        let mut selected = 0;
                        let mut selected_restorable = false;
                        let sessions: Vec<_> = workspace
                            .sessions
                            .iter()
                            .enumerate()
                            .filter(|(_, session)| AgentKind::from_kind(&session.kind).is_some())
                            .enumerate()
                            .map(|(saved_index, (index, session))| {
                                if index == workspace.selected {
                                    selected = saved_index;
                                    selected_restorable = true;
                                }
                                if workspace_index == project.active
                                    && Some(index) == project.secondary_session
                                {
                                    secondary_session = Some(saved_index);
                                }
                                let process = foreground.get(&session.id);
                                let saved =
                                    self.saved_session(session, &workspace.tree.path, process);
                                observe(
                                    (index_of_project, workspace_index, saved_index),
                                    session,
                                    &saved,
                                    process,
                                );
                                saved
                            })
                            .collect();
                        // The fallback index 0 collides with a peer that is the first restorable
                        // terminal; any other restorable terminal can lead the split instead.
                        if workspace_index == project.active
                            && !selected_restorable
                            && secondary_session == Some(selected)
                            && sessions.len() > 1
                        {
                            selected = 1;
                        }
                        let current_split = (workspace_index == project.active)
                            .then(|| project.terminal_split())
                            .flatten();
                        let saved_index = |id| {
                            workspace
                                .sessions
                                .iter()
                                .filter(|session| AgentKind::from_kind(&session.kind).is_some())
                                .position(|session| session.id == id)
                        };
                        let terminal_splits = workspace
                            .terminal_splits
                            .iter()
                            .copied()
                            .filter(|split| {
                                current_split.is_none_or(|current| {
                                    !split.contains(current.primary)
                                        && !split.contains(current.secondary)
                                })
                            })
                            .chain(current_split)
                            .filter_map(|split| {
                                Some(restore::SavedTerminalSplit {
                                    primary: saved_index(split.primary)?,
                                    secondary: saved_index(split.secondary)?,
                                    layout: match split.layout {
                                        LayoutMode::Full => return None,
                                        LayoutMode::Vertical => restore::SavedLayout::Vertical,
                                        LayoutMode::Horizontal => restore::SavedLayout::Horizontal,
                                    },
                                    split_ratio: split.split_ratio,
                                    height_ratio: split.height_ratio,
                                })
                            })
                            .collect();
                        restore::SavedWorkspace {
                            label: workspace.custom_name.clone(),
                            path: workspace.tree.path.clone(),
                            source: workspace
                                .source
                                .clone()
                                .filter(|source| source.to_str().is_some()),
                            sessions,
                            selected,
                            terminal_splits,
                        }
                    })
                    .collect::<Vec<_>>();
                // Non-restorable sessions (for example Docker logs) must never
                // turn a saved split into two views of the same terminal.
                let keep_split = project.secondary_session.is_none()
                    || secondary_session
                        .is_some_and(|selected| selected != workspaces[project.active].selected);
                restore::SavedProject {
                    label: project.custom_name.then(|| project.name.clone()),
                    terminal_only: project.repository.is_none(),
                    workspaces,
                    active: project.active,
                    secondary: project.secondary.filter(|_| keep_split),
                    secondary_session: secondary_session.filter(|_| keep_split),
                    tiled: project.tiled,
                    focus_secondary: keep_split && project.focus_secondary,
                    layout: match if keep_split {
                        project.layout
                    } else {
                        LayoutMode::Full
                    } {
                        LayoutMode::Full => restore::SavedLayout::Full,
                        LayoutMode::Vertical => restore::SavedLayout::Vertical,
                        LayoutMode::Horizontal => restore::SavedLayout::Horizontal,
                    },
                    split_ratio: project.split_ratio,
                    height_ratio: project.height_ratio,
                    grid_sizes: project.grid_sizes.clone(),
                }
            })
            .collect();
        restore::Snapshot {
            version: restore::VERSION,
            projects,
            active_project,
            native_keys: self.native_keys,
            overview_sidebar: self.overview_sidebar,
            overview_sizes: self.overview_sizes,
            resource_width: self.resource_width,
            background_agents: self.background_agents,
            legacy_cpu_percent: Default::default(),
        }
    }

    fn checkpoint(&mut self, store: &mut Option<restore::Store>) -> bool {
        if !self.state_dirty {
            return false;
        }
        self.state_dirty = false;
        let Some(owner) = store.as_ref() else {
            return false;
        };
        let snapshot = self.snapshot();
        if self.last_saved.as_ref() == Some(&snapshot) {
            return false;
        }
        if let Err(error) = owner.save(&snapshot) {
            self.show_error(format!(
                "Workspace could not be saved: {error:#}. Saving disabled for this window."
            ));
            if let Some(window) = &mut self.link
                && let Some(runtime) = &mut window.publisher
            {
                if let Err(error) = runtime.detach_workspace() {
                    window.publisher = None;
                    self.show_error(format!("Could not detach linked jobs: {error:#}"));
                } else {
                    // A later owner may restore these IDs from the last successful
                    // checkpoint. The now-independent window needs its own IDs.
                    self.link_ids.retain(|_, pane| {
                        window
                            .settling
                            .iter()
                            .any(|claim| pane.id.as_ref() == Some(&claim.handoff.job))
                    });
                    window.next_publish = Instant::now();
                    window.publish_pending = true;
                }
            }
            *store = None;
            self.unsaved_window = true;
            return true;
        }
        self.last_saved = Some(snapshot);
        false
    }

    /// Gemini's native conversation picker can switch IDs without firing a start hook.
    /// Freeze the topology while its PTYs still exist, then let its exit hook publish the final ID.
    fn checkpoint_on_exit(
        &self,
        store: Option<&restore::Store>,
        _events: &mpsc::Receiver<Event>,
    ) -> Result<()> {
        let Some(store) = store else { return Ok(()) };
        #[cfg(not(target_os = "linux"))]
        let snapshot = self.snapshot();
        #[cfg(target_os = "linux")]
        let snapshot = {
            let mut clients = Vec::new();
            let mut snapshot = self.snapshot_observing(|indices, pane, saved, process| {
                if saved.kind == "gemini"
                    && let Some(client) = process.filter(|p| p.kind == "gemini")
                    && let Ok(start) = crate::terminal::process_start(client.pid)
                    && let Some(group) = pane.foreground_group()
                {
                    clients.push((indices, client.pid, start, group));
                }
            });
            clients
                .retain(|&(_, pid, start, group)| crate::terminal::request_exit(pid, start, group));
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline
                && clients.iter().any(|&(_, pid, start, _)| {
                    crate::terminal::process_stat(pid).is_ok_and(|p| !p.zombie && p.start == start)
                })
            {
                // Drain notifications so the integration server can acknowledge each closing CLI.
                // An exit during this phase must not remove a pane from the frozen topology.
                let _ = _events.recv_timeout(Duration::from_millis(25));
            }
            for ((project, workspace, session), pid, start, _) in clients {
                if let Some(id) = crate::native_chat::gemini_identity_at(&self.socket, pid, start) {
                    snapshot.projects[project].workspaces[workspace].sessions[session].resume =
                        Some(id);
                }
            }
            snapshot
        };
        if self.last_saved.as_ref() != Some(&snapshot) {
            store
                .save(&snapshot)
                .context("saving workspace before exit")?;
        }
        Ok(())
    }

    fn navigation_animating(&self) -> bool {
        match &self.modal {
            Some(Modal::Overview(browser)) => {
                self.window_focused
                    && self.interaction_visible
                    && self.alert.is_none()
                    && browser.animating()
            }
            _ => self.tab_motion.revealing(),
        }
    }

    /// How long until every visible pane is ready if no more output arrives.
    /// After a layout change, use the new panes even before their first draw.
    fn frame_hold(&self, revealing_drawn_panes: bool) -> Duration {
        if let Some(Modal::Overview(browser)) = &self.modal {
            // The dashboard reads the selected preview at its existing PTY size. Only that
            // session's synchronized update can have an incomplete frame on display.
            return browser
                .preview_pane(self)
                .map_or(Duration::ZERO, |pane| pane.frame_hold(true));
        }
        // After the first frame at the new size, tab motion can share normal output updates.
        // An open synchronized update always protects the pane, even during a reveal or drag.
        let sync_only = self.split_drag.is_some() || self.resources_drag || revealing_drawn_panes;
        let hold = |workspace: usize, session: usize| {
            self.project
                .workspaces
                .get(workspace)
                .and_then(|workspace| workspace.sessions.get(session))
                .map_or(Duration::ZERO, |session| session.frame_hold(sync_only))
        };
        if self.next_panes.is_empty() {
            self.panes
                .iter()
                .map(|pane| hold(pane.workspace, pane.session))
                .max()
        } else {
            self.next_panes
                .iter()
                .map(|&(workspace, session)| hold(workspace, session))
                .max()
        }
        .unwrap_or_default()
    }

    pub(crate) fn update_visible_sessions(&mut self, tiles: &[crate::tiles::Tile]) -> Result<()> {
        let visible = tiles.iter().filter_map(|tile| {
            self.project.workspaces[tile.workspace]
                .sessions
                .get(tile.session)
                .map(|pane| pane.id)
        });
        if self.visible_sessions.iter().copied().eq(visible.clone()) {
            return Ok(());
        }
        let visible = visible.collect();
        for id in std::mem::replace(&mut self.visible_sessions, visible) {
            if !self.visible_sessions.contains(&id)
                && let Some((slot, workspace, index)) = self.find_session(id)
            {
                self.project_mut(slot).workspaces[workspace].sessions[index].hide()?;
            }
        }
        Ok(())
    }

    pub fn focused_index(&self) -> usize {
        if self.project.layout != LayoutMode::Full && self.project.focus_secondary {
            self.project.secondary.unwrap_or(self.project.active)
        } else {
            self.project.active
        }
    }
    pub fn focused(&self) -> &Workspace {
        &self.project.workspaces[self.focused_index()]
    }
    pub fn focused_session_index(&self) -> usize {
        self.project
            .pane_session(self.project.layout != LayoutMode::Full && self.project.focus_secondary)
    }
    pub fn focused_session(&self) -> Option<&Session> {
        self.focused().sessions.get(self.focused_session_index())
    }

    /// A visible tab is read only while the window is focused and no overlay hides its output.
    pub fn acknowledge_viewed(&mut self, workspace: usize, session: usize) {
        if !self.window_focused
            || !self.interaction_visible
            || self.modal.is_some()
            || self.alert.is_some()
        {
            return;
        }
        if let Some(session) = self.project.workspaces[workspace].sessions.get_mut(session) {
            session.completed = false;
            session.program_unread = false;
        }
    }

    fn select_session(&mut self, selected: usize) {
        let index = self.focused_index();
        self.project.remember_terminal_split();
        if !self.project.restore_terminal_split(index, selected) {
            if self.project.secondary_session.is_some() {
                self.project.show_full(index, selected);
            } else {
                self.project.workspaces[index].selected = selected;
            }
        }
        self.workspace_changed();
    }
    fn show_alert(&mut self, title: &'static str, text: impl Into<String>) {
        self.finish_split_drag();
        self.scroll_drag = None;
        let _ = self.release_mouse();
        let text = text.into();
        if let Some(alert) = &mut self.alert {
            alert.text.push_str("\n\n");
            alert.text.push_str(title);
            alert.text.push_str(": ");
            alert.text.push_str(&text);
        } else {
            self.alert = Some(Alert { title, text });
        }
        // Keep a broken child or repeated background failures from growing the dialog forever.
        let text = &mut self.alert.as_mut().unwrap().text;
        const MAX_BYTES: usize = 16 * 1024;
        if text.len() > MAX_BYTES {
            let mut start = text.len() - MAX_BYTES;
            while !text.is_char_boundary(start) {
                start += 1;
            }
            text.drain(..start);
        }
    }

    fn show_error(&mut self, text: impl Into<String>) {
        self.show_alert("Error", text);
    }

    fn git_repository(&self) -> Result<&worktree::Repository> {
        self.project.repository.as_ref().context(
            "Open a Git project first. Terminal-only workspaces do not have worktrees or Docker environments.",
        )
    }

    fn focused_repository(&self) -> Result<worktree::Repository> {
        Ok(worktree::Repository {
            root: self.focused().tree.path.clone(),
            common_dir: self.git_repository()?.common_dir.clone(),
        })
    }

    fn all_workspaces_mut(&mut self) -> impl Iterator<Item = &mut Workspace> {
        std::iter::once(&mut self.project)
            .chain(self.saved_projects.iter_mut())
            .flat_map(|project| project.workspaces.iter_mut())
    }

    fn project_at(&self, slot: Option<usize>) -> &Project {
        slot.map_or(&self.project, |slot| &self.saved_projects[slot])
    }

    /// The project in `slot`: `None` is the current project, `Some(i)` is `saved_projects[i]`.
    fn project_mut(&mut self, slot: Option<usize>) -> &mut Project {
        match slot {
            None => &mut self.project,
            Some(index) => &mut self.saved_projects[index],
        }
    }

    /// Resolve a stable project order, retaining the distinction between current and absent.
    fn project_slot(&self, order: u64) -> Option<Option<usize>> {
        if order == self.project.order {
            Some(None)
        } else {
            self.saved_projects
                .binary_search_by_key(&order, |project| project.order)
                .ok()
                .map(Some)
        }
    }

    /// Where session `id` is, in any open project: the project's slot (as `project_mut` takes
    /// it), and the indices of its workspace and of the session in it.
    fn find_session(&self, id: u64) -> Option<(Option<usize>, usize, usize)> {
        project_slots(&self.project, &self.saved_projects).find_map(|(slot, project)| {
            project
                .workspaces
                .iter()
                .enumerate()
                .find_map(|(workspace, open)| {
                    let session = open.sessions.iter().position(|s| s.id == id)?;
                    Some((slot, workspace, session))
                })
        })
    }

    /// The keyboard traversal order across projects, workspaces, and sessions.
    fn tabs(&self) -> impl DoubleEndedIterator<Item = (Option<usize>, usize, Option<usize>)> + '_ {
        project_slots(&self.project, &self.saved_projects).flat_map(move |(slot, project)| {
            project
                .workspaces
                .iter()
                .enumerate()
                .flat_map(move |(w, workspace)| {
                    (0..workspace.sessions.len().max(1)).filter_map(move |session| {
                        let pane = workspace.sessions.get(session);
                        pane.is_none_or(|s| self.chat_strip.shows_session(s))
                            .then_some((slot, w, pane.map(|_| session)))
                    })
                })
        })
    }

    fn next_attention(&mut self) -> Result<()> {
        let focused = self.focused_session().map(|s| s.id);
        let mut first = None;
        let mut next = None;
        let mut past_focus = false;
        'projects: for (slot, project) in project_slots(&self.project, &self.saved_projects) {
            for (w, workspace) in project.workspaces.iter().enumerate() {
                for (i, pane) in workspace.sessions.iter().enumerate() {
                    if Some(pane.id) == focused {
                        past_focus = true;
                        continue;
                    }
                    if !self.chat_strip.shows_session(pane) {
                        continue;
                    }
                    if pane.state == AgentState::Blocked
                        || pane.completed
                        || pane.program_unread
                        || pane
                            .program_status
                            .as_ref()
                            .is_some_and(|r| r.state == crate::program_status::State::Blocked)
                    {
                        let target = (slot, w, i);
                        first.get_or_insert(target);
                        if past_focus {
                            next = Some(target);
                            break 'projects;
                        }
                    }
                }
            }
        }
        if let Some((slot, w, i)) = next.or(first) {
            self.focus_tab(slot, w, Some(i))?;
        } else {
            self.show_alert("Pane activity", "No other pane needs your attention.");
        }
        Ok(())
    }

    /// Follow the adjacent session, then workspace, then project in tab-bar order.
    fn adjacent_tab(&self, forward: bool) -> Option<(Option<usize>, usize, Option<usize>)> {
        let current = (
            self.project.order,
            self.focused_index(),
            self.focused_session_index(),
        );
        let order = |&(slot, workspace, session): &(_, _, Option<usize>)| {
            (self.project_at(slot).order, workspace, session.unwrap_or(0))
        };
        if forward {
            self.tabs()
                .find(|tab| order(tab) > current)
                .or_else(|| self.tabs().next())
        } else {
            self.tabs()
                .rfind(|tab| order(tab) < current)
                .or_else(|| self.tabs().next_back())
        }
    }

    /// Park an offline view on its existing PTY. Choose an already-open neighbor without
    /// starting a shell or changing the target of a pending dialog.
    fn focus_available_tab(&mut self) -> bool {
        if self.modal.is_some()
            || self.alert.is_some()
            || self.project.workspaces.is_empty()
            || self
                .focused_session()
                .is_none_or(|s| self.chat_strip.shows_session(s))
        {
            return false;
        }
        let focused = self.focused_index();
        let current = self.focused_session_index();
        let neighbor = self
            .tabs()
            .filter_map(|(slot, w, session)| Some((slot, w, session?)))
            .min_by_key(|(slot, w, s)| {
                (slot.is_some(), focused.abs_diff(*w), current.abs_diff(*s))
            });
        if let Some((slot, workspace, session)) = neighbor {
            if let Some(slot) = slot {
                self.swap_project(slot);
            }
            self.focus_workspace(workspace);
            self.select_session(session);
            return true;
        }
        false
    }

    fn swap_project(&mut self, index: usize) {
        self.workspace_changed();
        let saved = &mut self.saved_projects;
        let position = saved.partition_point(|project| project.order < self.project.order);
        std::mem::swap(&mut self.project, &mut saved[index]);
        // Only the former current project is out of order.
        if index < position {
            saved[index..position].rotate_left(1);
        } else {
            saved[position..=index].rotate_right(1);
        }
    }

    fn switch_project(&mut self, index: usize, workspace: Option<usize>) -> Result<()> {
        self.swap_project(index);
        self.modal = None;
        let workspace = workspace.unwrap_or_else(|| self.focused_index());
        self.select_workspace(workspace, None)
    }

    fn focus_tab(
        &mut self,
        slot: Option<usize>,
        workspace: usize,
        session: Option<usize>,
    ) -> Result<()> {
        let project = match slot {
            Some(index) => self.saved_projects.get(index),
            None => Some(&self.project),
        };
        let Some(open) = project.and_then(|project| project.workspaces.get(workspace)) else {
            return Ok(());
        };
        if session.is_some_and(|index| index >= open.sessions.len()) {
            return Ok(());
        }
        if let Some(index) = slot {
            self.swap_project(index);
            self.modal = None;
        }
        if let Some(session) = session {
            self.focus_workspace(workspace);
            self.select_session(session);
            Ok(())
        } else if self.focused_index() == workspace {
            self.ensure_session(workspace)
        } else {
            self.select_workspace(workspace, None)
        }
    }

    /// `fresh_tab` (Home) opens another tab for a plain folder even if it is already open,
    /// and another session in the tab of a Git checkout, whose id must stay unique.
    fn open_project(
        &mut self,
        mut project: Project,
        agent: Option<AgentKind>,
        fresh_tab: bool,
    ) -> Result<()> {
        self.ensure_checkout_available(&project.workspaces[project.active].tree.path)?;
        self.workspace_changed();
        if !self.project.same_project(&project) {
            if let Some(index) = self
                .saved_projects
                .iter()
                .position(|saved| saved.same_project(&project))
            {
                self.swap_project(index);
            } else {
                project.order = self
                    .saved_projects
                    .last()
                    .map_or(0, |saved| saved.order)
                    .max(self.project.order)
                    + 1;
                let previous = std::mem::replace(&mut self.project, project);
                let position = self
                    .saved_projects
                    .partition_point(|saved| saved.order < previous.order);
                self.saved_projects.insert(position, previous);
                self.modal = None;
                return self.select_workspace(self.focused_index(), agent);
            }
        }
        // Reopening a folder selects its worktree without duplicating its sessions.
        let tree = project.workspaces.swap_remove(project.active).tree;
        let reused = self
            .project
            .workspaces
            .iter()
            .position(|w| w.tree.id == tree.id)
            .filter(|_| !(fresh_tab && self.project.repository.is_none()));
        let index = if let Some(index) = reused {
            index
        } else {
            self.project.workspaces.push(Workspace::new(tree));
            self.project.workspaces.len() - 1
        };
        self.project.remember_terminal_split();
        self.project
            .show_full(self.focused_index(), self.focused_session_index());
        self.modal = None;
        if fresh_tab && reused.is_some() {
            if let Some(agent) = agent {
                self.spawn(index, agent.as_str(), None)?;
            } else {
                self.refresh_settings()?;
                self.spawn(index, self.default_agent().as_str(), None)?;
            }
            return self.select_workspace(index, None);
        }
        self.select_workspace(index, agent)
    }

    fn spawn(
        &mut self,
        index: usize,
        kind: &str,
        command: Option<(String, Vec<String>)>,
    ) -> Result<()> {
        self.spawn_in(None, index, kind, command)
    }

    fn spawn_in(
        &mut self,
        slot: Option<usize>,
        index: usize,
        kind: &str,
        command: Option<(String, Vec<String>)>,
    ) -> Result<()> {
        self.spawn_session(slot, index, kind, command, None, true)
    }

    /// Starts a session in workspace `index` of the project in `slot`, reopening the chat
    /// `resume` names. Unless `select` is set, the tab keeps showing the session it shows.
    fn spawn_session(
        &mut self,
        slot: Option<usize>,
        index: usize,
        kind: &str,
        command: Option<(String, Vec<String>)>,
        resume: Option<integration::Resume<'_>>,
        select: bool,
    ) -> Result<()> {
        let session = self.start_session(slot, index, kind, command, resume)?;
        let workspace = &mut self.project_mut(slot).workspaces[index];
        workspace.sessions.push(session);
        let selected = workspace.sessions.len() - 1;
        self.tab_views.clear();
        if !select {
            self.state_dirty = true;
        } else if slot.is_none() && index == self.focused_index() {
            self.select_session(selected);
        } else {
            self.project_mut(slot).workspaces[index].selected = selected;
            self.state_dirty = true;
        }
        Ok(())
    }

    fn start_session(
        &mut self,
        slot: Option<usize>,
        index: usize,
        kind: &str,
        command: Option<(String, Vec<String>)>,
        resume: Option<integration::Resume<'_>>,
    ) -> Result<Session> {
        let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
        self.ensure_checkout_available(&project.workspaces[index].tree.path)?;
        if let Some(agent) = AgentKind::from_kind(kind) {
            anyhow::ensure!(
                self.settings.allows(agent),
                "{} is disabled in Crit settings",
                agent.label()
            );
        }
        let (cols, rows) = crossterm::terminal::size()?;
        let area = ui::terminal_area(
            ratatui::layout::Size::new(cols, rows),
            self.resource_columns(cols),
        );
        let body = ui::single_pane_body(area, kind);
        let session = Session::spawn(
            self.next_session,
            kind,
            resume,
            &project.workspaces[index].tree.path,
            &self.socket,
            self.tx.clone(),
            body.height,
            body.width,
            command,
            self.background_agents,
            self.sandbox.as_ref(),
        )?;
        self.next_session += 1;
        Ok(session)
    }
    fn ensure_session(&mut self, index: usize) -> Result<()> {
        if self.project.workspaces[index].sessions.is_empty() {
            self.refresh_settings()?;
            self.spawn(index, self.default_agent().as_str(), None)?;
        }
        Ok(())
    }
    /// Change focus without ensuring a session: sidebar navigation must never start one.
    fn focus_workspace(&mut self, index: usize) {
        if index >= self.project.workspaces.len() {
            return;
        }
        self.workspace_changed();
        if self.project.secondary_session.is_some() && index != self.project.active {
            self.project.remember_terminal_split();
            let previous = self.project.active;
            self.project.workspaces[previous].selected = self.focused_session_index();
            self.project
                .show_full(index, self.project.workspaces[index].selected);
        }
        if self.project.secondary_session.is_some() {
            // Selecting the shared tab keeps its currently focused terminal.
        } else if self.project.layout != LayoutMode::Full && self.project.secondary == Some(index) {
            self.project.focus_secondary = true;
        } else if self.project.active == index {
            self.project.focus_secondary = false;
        } else if self.project.layout != LayoutMode::Full && self.project.focus_secondary {
            self.project.secondary = Some(index);
        } else {
            self.project.active = index;
        }
        if self.project.layout == LayoutMode::Full {
            self.project
                .restore_terminal_split(index, self.project.workspaces[index].selected);
        }
    }

    fn select_workspace(&mut self, index: usize, agent: Option<AgentKind>) -> Result<()> {
        if index >= self.project.workspaces.len() {
            return Ok(());
        }
        self.focus_workspace(index);
        if let Some(agent) = agent {
            let kind = agent.as_str();
            if let Some(selected) = self.project.workspaces[index]
                .sessions
                .iter()
                .position(|session| session.kind == kind && session.alive.load(Ordering::Acquire))
            {
                self.select_session(selected);
            } else {
                self.spawn(index, kind, None)?;
            }
        } else {
            self.ensure_session(index)?;
        }
        Ok(())
    }
    fn check(&mut self, index: usize, operation: CheckOperation) -> Result<()> {
        let session = if index == self.focused_index() {
            self.focused_session_index()
        } else {
            self.project.workspaces[index].selected
        };
        self.check_target(
            crate::overview::Target {
                slot: None,
                workspace: index,
                session: Some(session),
            },
            operation,
        )
    }

    fn check_target(
        &self,
        target: crate::overview::Target,
        operation: CheckOperation,
    ) -> Result<()> {
        let project = target
            .slot
            .map_or(&self.project, |slot| &self.saved_projects[slot]);
        anyhow::ensure!(project.repository.is_some(), "Open a Git project first.");
        let workspace = &project.workspaces[target.workspace];
        anyhow::ensure!(!workspace.removing, "This worktree is being removed.");
        let owner = if operation == CheckOperation::Status {
            None
        } else {
            let selected = target
                .session
                .context("Open a terminal or agent in this worktree first.")?;
            let session = workspace
                .sessions
                .get(selected)
                .context("Open a terminal or agent in this worktree first.")?;
            Some(checks::Owner::session(
                session
                    .pid()
                    .context("The pane's process has already ended.")?,
                session.id,
            )?)
        };
        self.jobs
            .try_send(Job::Check {
                tree: workspace.tree.clone(),
                operation,
                owner,
                source: workspace.source.clone(),
            })
            .context("command queue is busy")?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn end_check(&mut self, session: u64, automatic_before: Option<u64>) {
        // Pane death also wakes the coordinator through its pidfd. An idle
        // agent stays alive, so its lifecycle event needs an authoritative scan.
        if automatic_before.is_none()
            && !self
                .checks
                .iter()
                .flat_map(|view| view.active.iter().chain(&view.queue))
                .any(|entry| {
                    entry.owner.window == std::process::id() && entry.owner.session == session
                })
        {
            return;
        }
        let tx = self.tx.clone();
        let worker = std::thread::Builder::new()
            .name("check-release".into())
            .spawn(move || {
                let window = std::process::id();
                let result = match automatic_before {
                    Some(cutoff) => checks::finish_turn(window, session, cutoff),
                    None => checks::close_session(window, session),
                };
                if let Err(error) = result {
                    let _ = tx.send(Event::Error(format!("Check cleanup is blocked: {error:#}")));
                }
            });
        if let Err(error) = worker {
            self.show_error(format!("Could not start check cleanup: {error}"));
        }
    }
    fn full_width(&mut self) {
        self.project.tiled = false;
        let selected = self.focused_session_index();
        self.workspace_changed();
        let workspace = self.focused_index();
        if let Some(split) = self.project.terminal_split() {
            self.project.workspaces[workspace]
                .terminal_splits
                .retain(|saved| !saved.contains(split.primary));
        }
        self.project.show_full(workspace, selected);
    }

    fn split(&mut self, layout: LayoutMode) -> Result<()> {
        if !self.project.tiled && self.project.layout == layout {
            self.full_width();
            return Ok(());
        }
        self.modal = Some(Modal::Split {
            layout,
            selected: 0,
            pointer: NewTabPointer::default(),
        });
        Ok(())
    }

    /// Opens a shell in the focused workspace's folder beside the focused session, whatever
    /// that session runs: a terminal next to the agent, as its name says, so that Ctrl+D in
    /// the agent leaves the terminal at full width rather than another agent.
    fn split_terminal(&mut self, layout: LayoutMode) -> Result<()> {
        let index = self.focused_index();
        self.ensure_session(index)?;
        let selected = self.focused_session_index();
        self.spawn(index, "shell", None)?;
        let secondary = self.project.workspaces[index].sessions.len() - 1;
        self.workspace_changed();
        self.project.workspaces[index].selected = selected;
        self.project.active = index;
        self.project.secondary = Some(index);
        self.project.secondary_session = Some(secondary);
        self.project.focus_secondary = true;
        self.project.tiled = false;
        self.project.layout = layout;
        self.project.remember_terminal_split();
        Ok(())
    }
    /// Shows `index` next to the focused worktree; `focus_new` moves focus into it.
    fn split_with(
        &mut self,
        layout: LayoutMode,
        index: usize,
        focus_new: bool,
        agent: Option<AgentKind>,
    ) -> Result<()> {
        self.full_width();
        self.project.secondary = Some(index);
        self.project.focus_secondary = focus_new;
        self.project.tiled = false;
        self.project.layout = layout;
        if let Some(agent) = agent {
            self.spawn(index, agent.as_str(), None)?;
        } else {
            self.ensure_session(index)?;
        }
        Ok(())
    }
    fn default_agent(&self) -> AgentKind {
        self.agent_override
            .filter(|&agent| self.settings.allows(agent))
            .unwrap_or_else(|| self.settings.default_agent())
    }

    fn refresh_settings(&mut self) -> Result<()> {
        self.settings = Settings::read_from(&self.settings_path)?;
        Ok(())
    }

    fn program_choices(&mut self) -> Result<(Vec<AgentKind>, usize)> {
        self.refresh_settings()?;
        let choices: Vec<_> = self
            .settings
            .enabled
            .iter()
            .copied()
            .chain([AgentKind::Shell])
            .collect();
        let selected = choices
            .iter()
            .position(|&choice| choice == self.default_agent())
            .unwrap_or(0);
        Ok((choices, selected))
    }

    fn choose_agent(&mut self, target: AgentTarget) -> Result<()> {
        let (choices, selected) = self.program_choices()?;
        self.modal = Some(Modal::ChooseAgent {
            choices,
            selected,
            target,
            folder: None,
        });
        Ok(())
    }

    fn accept_agent(&mut self, target: AgentTarget, agent: AgentKind) -> Result<()> {
        match target {
            AgentTarget::OpenProject { path } => self.open_path(path, Some(agent), false)?,
            AgentTarget::NewWorktree {
                repository,
                branch,
                split,
            } => {
                self.jobs
                    .try_send(Job::Create {
                        repository,
                        branch,
                        base: None,
                        agent: Some(agent),
                        split,
                    })
                    .context("command queue is busy")?;
            }
            AgentTarget::Checkout { project, tree } => {
                self.open_checkout(&project, &tree, Some(agent))?
            }
            AgentTarget::Session { workspace, session } => {
                let (slot, index) = project_slots(&self.project, &self.saved_projects)
                    .find_map(|(slot, project)| {
                        project
                            .workspaces
                            .iter()
                            .position(|w| {
                                w.instance == workspace
                                    && session.is_none_or(|id| {
                                        w.sessions.iter().any(|pane| pane.id == id)
                                    })
                            })
                            .map(|index| (slot, index))
                    })
                    .context("The session's tab is no longer open")?;
                self.spawn_in(slot, index, agent.as_str(), None)?;
                let pane = self.project_mut(slot).workspaces[index].sessions.len() - 1;
                self.focus_tab(slot, index, Some(pane))?;
            }
        }
        Ok(())
    }

    fn open_checkout(
        &mut self,
        project: &Path,
        picked: &Worktree,
        agent: Option<AgentKind>,
    ) -> Result<()> {
        self.ensure_checkout_available(&picked.path)?;
        if self.project.common_dir() != Some(project) {
            let index = self
                .saved_projects
                .iter()
                .position(|saved| saved.common_dir() == Some(project))
                .context("The checkout's project is no longer open")?;
            self.swap_project(index);
        }
        let tree = self
            .project
            .trees
            .iter()
            .find(|tree| tree.id == picked.id && tree.path == picked.path && tree.is_checkout())
            .context("The checkout is no longer available; reopen the worktree list")?
            .clone();
        let index = if let Some(index) = self
            .project
            .workspaces
            .iter()
            .position(|workspace| workspace.tree.id == tree.id)
        {
            index
        } else {
            self.project.workspaces.push(Workspace::new(tree));
            self.project.workspaces.len() - 1
        };
        self.select_workspace(index, agent)
    }

    fn list_worktrees(
        &mut self,
        repository: worktree::Repository,
        agent: Option<AgentKind>,
    ) -> Result<()> {
        if self.project.common_dir() != Some(repository.common_dir.as_path()) {
            let index = self
                .saved_projects
                .iter()
                .position(|saved| saved.common_dir() == Some(repository.common_dir.as_path()))
                .context("The checkout's project is no longer open")?;
            self.swap_project(index);
        }
        let request = self.new_request();
        self.jobs
            .try_send(Job::List {
                request,
                repository,
                agent,
            })
            .context("command queue is busy")?;
        self.modal = Some(Modal::Loading {
            request,
            message: "Reading worktrees...",
            retry: None,
        });
        Ok(())
    }

    /// Closes the focused tab and its processes, keeping its checkout and data.
    fn close_workspace(&mut self) {
        self.close_tab(None, self.focused_index());
    }

    /// Closes tab `index` of the project in `slot`, keeping its checkout and data.
    /// Closing the last project ends Crit; saved metadata never revives a check turn.
    fn close_tab(&mut self, slot: Option<usize>, index: usize) {
        self.workspace_changed();
        #[cfg(target_os = "linux")]
        {
            let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
            let sessions: Vec<_> = project.workspaces[index]
                .sessions
                .iter()
                .map(|s| s.id)
                .collect();
            for id in sessions {
                self.end_check(id, None);
            }
        }
        let project = self.project_mut(slot);
        if project.workspaces.len() > 1 {
            project.close_workspace(index);
            return;
        }
        match slot {
            Some(saved) => {
                self.saved_projects.remove(saved);
            }
            None => match self.saved_projects.pop() {
                Some(project) => self.project = project,
                None => {
                    self.project.workspaces.clear();
                    self.should_quit = true;
                }
            },
        }
        if let Some(Modal::SwitchProject { selected }) = &mut self.modal {
            if self.saved_projects.is_empty() {
                self.modal = None;
            } else {
                // Removing an earlier row must keep the same project highlighted.
                let removed = slot.unwrap_or(self.saved_projects.len());
                *selected = (*selected - usize::from(removed < *selected))
                    .min(self.saved_projects.len() - 1);
            }
        }
    }

    /// Closes session `session` of workspace `workspace` in the project in `slot` (as
    /// `project_mut` takes it), as Kitty closes a window: its pane gives way as
    /// `Project::remove_session` describes, and a tab left without sessions closes as
    /// `close_tab` describes, which can end Crit.
    fn close_session(
        &mut self,
        slot: Option<usize>,
        workspace: usize,
        session: usize,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        let id = self.project_mut(slot).workspaces[workspace].sessions[session].id;
        #[cfg(target_os = "linux")]
        self.end_check(id, None);
        let focused = slot.is_none()
            && workspace == self.focused_index()
            && session == self.focused_session_index();
        let project = self.project_mut(slot);
        project.remove_session(workspace, session);
        let emptied = project.workspaces[workspace].sessions.is_empty();
        self.workspace_changed();
        if emptied {
            self.close_tab(slot, workspace);
            if self.should_quit {
                return Ok(());
            }
        }
        // A confirmation for what had the focus must not go on to act on what has it now.
        let stale = match &self.modal {
            Some(Modal::Confirm(Confirm::CloseSession | Confirm::CloseWorktree { .. })) => focused,
            Some(Modal::Confirm(
                Confirm::StopEnvironment
                | Confirm::StopCompose
                | Confirm::RemoveWorktree { tree: None },
            )) => focused && emptied,
            _ => false,
        };
        if stale {
            self.modal = None;
        }
        if focused && emptied {
            // As after Close tab, the tab that takes over the window gets a session.
            self.ensure_session(self.focused_index())?;
        }
        Ok(())
    }

    /// Session `id`'s program ended. A shell's pane closes like a Kitty window however it
    /// ended, and an agent's does when it quit (Ctrl+D or its own quit command) after
    /// `AGENT_STARTUP`. A failed agent stays open with its exit status in its header, and so
    /// does a Docker log follower, which ends along with the stack it follows.
    fn session_exited(
        &mut self,
        id: u64,
        code: String,
        success: bool,
        ran: Duration,
    ) -> Result<()> {
        // A session closed in Crit is gone before its program's exit is reported.
        let Some((slot, workspace, index)) = self.find_session(id) else {
            return Ok(());
        };
        let moving = self
            .link_ids
            .get(&id)
            .is_some_and(|job| job.paused_resume.is_some());
        let session = &mut self.project_mut(slot).workspaces[workspace].sessions[index];
        if moving {
            session.state = AgentState::Exited;
            session.completed = false;
            return Ok(());
        }
        session.refresh_program_status(true);
        let closes = match session.kind.as_str() {
            "shell" => true,
            kind if AgentKind::from_kind(kind).is_some() => success && ran >= Self::AGENT_STARTUP,
            _ => false,
        };
        if closes {
            if matches!(&self.modal, Some(Modal::Find(find)) if find.session == id) {
                self.modal = None;
            }
            return self.close_session(slot, workspace, index);
        }
        session.state = AgentState::Exited;
        session.completed = false;
        session.message = Some(code);
        #[cfg(target_os = "linux")]
        self.end_check(id, None);
        Ok(())
    }
    fn new_request(&mut self) -> u64 {
        let request = self.next_request;
        self.next_request += 1;
        request
    }

    fn navigation_error(&mut self, error: String) {
        if let Some(Modal::Loading {
            retry: Some(retry), ..
        }) = self.modal.take()
        {
            match retry {
                NavigationRetry::Intent(mut dialog) => {
                    Arc::make_mut(&mut dialog.conversation).pop();
                    dialog.error = Some(error);
                    self.modal = Some(Modal::Intent(dialog));
                }
                NavigationRetry::Folder(picker) => {
                    self.modal = Some(Modal::OpenProject(picker));
                    self.show_error(error);
                }
            }
        } else {
            self.show_error(error);
        }
    }

    fn open_intent(&mut self) -> Result<()> {
        self.refresh_settings()?;
        let request = self.new_request();
        let repository = self
            .project
            .repository
            .as_ref()
            .map(|repository| worktree::Repository {
                root: self.focused().tree.path.clone(),
                common_dir: repository.common_dir.clone(),
            });
        let known_projects = std::iter::once(&self.project)
            .chain(&self.saved_projects)
            .filter_map(|project| {
                project
                    .repository
                    .as_ref()
                    .map(|repository| repository.root.clone())
            })
            .collect();
        let ask_enabled = self.settings.allows(AgentKind::Omp);
        if ask_enabled {
            self.jobs
                .try_send(Job::IntentTargets {
                    request,
                    base: self.settings.project_root(&self.focused().tree.path),
                    repository,
                    known_projects,
                })
                .context("command queue is busy")?;
        }
        let context = serde_json::json!({
            "active_project": {
                "name": self.project.name,
                "path": self.project.path().to_string_lossy(),
                "common_dir": self.project.common_dir().map(Path::to_string_lossy),
                "is_git": self.project.repository.is_some(),
            },
            "focused_worktree": {
                "id": self.focused().tree.id,
                "path": self.focused().tree.path.to_string_lossy(),
                "branch": self.project.repository.as_ref().map(|_| &self.focused().tree.branch),
                "is_git": self.project.repository.is_some(),
            },
            "default_agent": self.default_agent(),
            "enabled_agents": self.settings.enabled.iter().copied().chain([AgentKind::Shell]).collect::<Vec<_>>(),
            "targets": [],
        });
        self.modal = Some(Modal::Intent(IntentDialog {
            input: String::new(),
            error: None,
            loading: ask_enabled,
            ask_enabled,
            pending: false,
            stale: false,
            worker: None,
            request,
            submitted: false,
            targets: Vec::new(),
            context: Arc::new(context),
            conversation: Arc::new(Vec::new()),
            cancel: Arc::new(AtomicBool::new(false)),
        }));
        Ok(())
    }

    fn start_intent(dialog: &mut IntentDialog, tx: &SyncSender<Event>) {
        if dialog.loading || dialog.pending || dialog.stale || dialog.input.trim().is_empty() {
            return;
        }
        dialog.submitted = false;
        dialog.error = None;
        dialog.pending = true;
        Arc::make_mut(&mut dialog.conversation).push(serde_json::json!({
            "role": "user", "content": dialog.input.trim(),
        }));
        if let Some(worker) = dialog.worker.take() {
            let _ = worker.join();
        }
        let request = dialog.request;
        let context = Arc::clone(&dialog.context);
        let conversation = Arc::clone(&dialog.conversation);
        let cancel = Arc::clone(&dialog.cancel);
        let tx = tx.clone();
        match std::thread::Builder::new()
            .name("intent".into())
            .spawn(move || {
                let result =
                    intent::resolve(intent::DEFAULT_MODEL, &context, &conversation, &cancel)
                        .map_err(|error| format!("{error:#}"));
                let mut event = Event::IntentResolved { request, result };
                while !cancel.load(Ordering::Acquire) {
                    match tx.try_send(event) {
                        Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => break,
                        Err(mpsc::TrySendError::Full(pending)) => event = pending,
                    }
                    // Closing the dialog can join us even while the UI queue is full.
                    std::thread::sleep(Duration::from_millis(25));
                }
            }) {
            Ok(worker) => dialog.worker = Some(worker),
            Err(error) => {
                dialog.pending = false;
                Arc::make_mut(&mut dialog.conversation).pop();
                dialog.error = Some(format!("Could not start interpreter: {error}"));
            }
        }
    }

    fn open_path(
        &mut self,
        path: PathBuf,
        agent: Option<AgentKind>,
        fresh_tab: bool,
    ) -> Result<()> {
        let request = self.new_request();
        self.queue_open_path(request, path, agent, fresh_tab)?;
        self.modal = Some(Modal::Loading {
            request,
            message: "Opening project...",
            retry: None,
        });
        Ok(())
    }

    fn queue_open_path(
        &self,
        request: u64,
        path: PathBuf,
        agent: Option<AgentKind>,
        fresh_tab: bool,
    ) -> Result<()> {
        self.jobs
            .try_send(Job::OpenProject {
                request,
                path,
                agent,
                fresh_tab,
            })
            .context("command queue is busy")
    }

    fn execute_intent(&mut self, plan: Plan, targets: &[IntentTarget]) -> Result<()> {
        let requested = match &plan {
            Plan::CreateWorktree { agent, .. } | Plan::Open { agent, .. } => *agent,
            Plan::Session { agent } => Some(*agent),
            _ => None,
        };
        if let Some(agent) = requested {
            anyhow::ensure!(
                self.settings.allows(agent),
                "{} is disabled in Crit settings",
                agent.label()
            );
        }
        match plan {
            Plan::Clarify { .. } => anyhow::bail!("A clarification cannot execute an action"),
            Plan::CreateWorktree {
                branch,
                base,
                agent,
            } => {
                let repository = self.focused_repository()?;
                self.jobs
                    .try_send(Job::Create {
                        repository,
                        branch,
                        base,
                        agent,
                        split: None,
                    })
                    .context("command queue is busy")?;
            }
            Plan::Open { target, agent } => {
                let target = targets
                    .iter()
                    .find(|candidate| candidate.id == target)
                    .context("The interpreter selected an unknown project or worktree")?;
                self.open_path(target.path.clone(), agent, false)?;
            }
            Plan::Session { agent } => self.spawn(self.focused_index(), agent.as_str(), None)?,
            Plan::Command { command } => self.run_command(command)?,
        }
        Ok(())
    }

    fn run_command(&mut self, command: IntentCommand) -> Result<()> {
        use IntentCommand::*;
        let index = self.focused_index();
        if matches!(
            command,
            OpenWorktree
                | NewWorktree
                | RequestCheck
                | ReleaseCheck
                | RebuildCheck
                | CheckStatus
                | CheckLogs
                | Preview
                | RemoveWorktree
        ) {
            self.git_repository()?;
        }
        match command {
            NewTab => self.action(Action::NewTab)?,
            AskCrit => self.action(Action::Launcher)?,
            ToggleAgentPriority => self.action(Action::ToggleAgentPriority)?,
            Overview => self.action(Action::Overview)?,
            Find => self.action(Action::Find)?,
            Zoom => self.action(Action::Zoom)?,
            Tile => {
                self.project.tiled = !self.project.tiled;
                self.workspace_changed();
            }
            Rename => self.rename_focused(),
            FilterChats => self.open_chat_filter(),
            MoveSession => {
                let session = self.focused_session().context("No session to move")?.id;
                self.begin_move(session)?;
            }
            Settings => {
                self.refresh_settings()?;
                self.modal = Some(Modal::Settings(SettingsDialog::new(
                    self.settings.clone(),
                    self.settings_path.clone(),
                )));
            }
            OpenProject => {
                self.refresh_settings()?;
                let request = self.new_request();
                self.modal = Some(Modal::OpenProject(ProjectPicker::new(
                    self.settings.project_root(&self.focused().tree.path),
                    &self.jobs,
                    request,
                )?));
            }
            OpenWorktree => self.list_worktrees(self.git_repository()?.clone(), None)?,
            SwitchProject => {
                if self.saved_projects.is_empty() {
                    self.show_error("No other project open. F1 → ask to open a project.");
                } else {
                    self.modal = Some(Modal::SwitchProject { selected: 0 });
                }
            }
            NewWorktree => {
                self.modal = Some(Modal::NewWorktree {
                    request: self.new_request(),
                    repository: self.focused_repository()?,
                    input: String::new(),
                    split: None,
                })
            }
            NewSession => self.choose_agent(AgentTarget::Session {
                workspace: self.focused().instance,
                session: self.focused_session().map(|session| session.id),
            })?,
            SplitVertical => self.split(LayoutMode::Vertical)?,
            SplitHorizontal => self.split(LayoutMode::Horizontal)?,
            FullWidth => self.full_width(),
            Balance => {
                if self.project.layout != LayoutMode::Full || self.project.tiled {
                    if self.project.tiled || self.project.layout == LayoutMode::Vertical {
                        self.project.split_ratio = restore::default_split_ratio();
                    }
                    if self.project.tiled || self.project.layout == LayoutMode::Horizontal {
                        self.project.height_ratio = restore::default_split_ratio();
                    }
                    if self.project.tiled {
                        self.project.grid_sizes = Default::default();
                    }
                    self.project.remember_terminal_split();
                    self.workspace_changed();
                }
            }
            SwapPanes => {
                if !self.project.tiled
                    && let Some(other) = self.project.secondary
                    && self.project.layout != LayoutMode::Full
                {
                    let project = &mut self.project;
                    if let Some(peer) = &mut project.secondary_session {
                        std::mem::swap(&mut project.workspaces[project.active].selected, peer);
                    } else {
                        project.secondary = Some(project.active);
                        project.active = other;
                    }
                    project.focus_secondary = !project.focus_secondary;
                    project.remember_terminal_split();
                    self.workspace_changed();
                }
            }
            NextAttention => self.next_attention()?,
            Worktrees => self.action(Action::Worktrees)?,
            ComposeUp | ComposeStatus | ComposeLogs => {
                let action = match command {
                    ComposeUp => "up",
                    ComposeStatus => "status",
                    ComposeLogs => "logs",
                    _ => unreachable!(),
                };
                self.spawn_compose(None, index, action, None)?;
            }
            ComposeDown => self.modal = Some(Modal::Confirm(Confirm::StopCompose)),
            Artifacts => {
                self.spawn(
                    index,
                    "artifacts",
                    Some((
                        crate::platform::executable_argument()?,
                        vec![crate::CURRENT_BUILD_ARG.into(), "artifacts".into()],
                    )),
                )?;
            }
            RequestCheck => self.check(index, CheckOperation::Request)?,
            ReleaseCheck => self.modal = Some(Modal::Confirm(Confirm::StopEnvironment)),
            RebuildCheck => self.check(index, CheckOperation::Rebuild)?,
            CheckStatus => self.check(index, CheckOperation::Status)?,
            CheckLogs => {
                let owner = self
                    .check_status()
                    .and_then(|view| view.active.as_ref())
                    .context("No active project check turn.")?;
                let repository = worktree::discover(&owner.worktree)?;
                let tree = crate::selected_tree(&repository, &owner.worktree)?;
                let mut args = compose::logs_args(&tree)?;
                // The pane keeps 512 rows of history, so older lines would only be parsed and
                // dropped.
                args.extend(["--tail".to_owned(), "512".to_owned()]);
                self.spawn(index, "logs", Some(("docker".into(), args)))?;
            }
            Preview => {
                let urls = self
                    .check_status()
                    .filter(|view| view.phase == checks::Phase::Active && view.active.is_some())
                    .and_then(|view| view.environment.as_ref())
                    .map(|environment| {
                        environment
                            .services
                            .iter()
                            .flat_map(|service| {
                                service.ports.iter().filter_map(|port| {
                                    port.tcp_endpoint().map(|addr| {
                                        (
                                            format!("{}:{}", service.name, port.container),
                                            format!("http://{addr}"),
                                        )
                                    })
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if urls.is_empty() {
                    self.show_error(
                        "No published check endpoints. Request the project check environment first.",
                    );
                } else {
                    self.modal = Some(Modal::Preview { urls, selected: 0 });
                }
            }
            CloseWorktree => self.action(Action::CloseWorktree)?,
            CloseSession => self.action(Action::CloseSession)?,
            RemoveWorktree => {
                self.modal = Some(Modal::Confirm(Confirm::RemoveWorktree { tree: None }))
            }
            Quit => self.action(Action::Quit)?,
            ToggleNative => self.action(Action::ToggleNative)?,
        }
        Ok(())
    }

    fn action(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Overview => {
                self.refresh_link_jobs();
                self.modal = Some(Modal::Overview(crate::overview::Overview::open(self)))
            }
            Action::Zoom => {
                if (self.project.tiled
                    && crate::tiles::sessions(&self.project, &self.chat_strip)
                        .nth(1)
                        .is_some())
                    || (self.project.secondary.is_some() && self.project.layout != LayoutMode::Full)
                {
                    let zoomed = !self.zoomed;
                    self.workspace_changed();
                    self.zoomed = zoomed;
                }
            }
            Action::ToggleNative => {
                if let Err(error) = self.outer_keys.set_native(!self.native_keys, &self.tx) {
                    self.show_alert("Terminal shortcuts", format!("{error:#}"));
                    return Ok(());
                }
                self.native_keys = !self.native_keys;
                self.state_dirty = true;
                if !matches!(&self.modal, Some(Modal::Removal { .. })) {
                    self.modal = None;
                }
            }
            Action::Launcher => self.open_intent()?,
            Action::Find => {
                let request = self.new_request();
                let session = self
                    .focused_session()
                    .context("No terminal open to search")?;
                let snapshot =
                    crate::find::Find::new(request, session.id, session.parser.lock().screen());
                self.modal = Some(Modal::Find(snapshot));
            }
            Action::Palette => {
                self.modal = Some(Modal::Commands(CommandPalette::new(self.new_request())));
            }
            Action::Worktrees => self.set_worktree_pane(self.worktree_pane.is_none()),
            Action::ToggleAgentPriority => {
                self.background_agents = !self.background_agents;
                self.state_dirty = true;
            }
            Action::Quit => self.modal = Some(Modal::Confirm(Confirm::Quit(Default::default()))),
            Action::NewTab => {
                self.modal = Some(Modal::NewTab(NewTabPicker::new(self)?));
            }
            Action::CloseWorktree | Action::CloseSession => {
                if let Some(pane) = self.focused_session()
                    && let Some(host) = &pane.remote_host
                {
                    if pane.state == AgentState::Exited {
                        self.exited_viewer_action(pane.id, ViewerAction::Close)?;
                    } else {
                        let name = pane.label.clone().unwrap_or_else(|| host.label.clone());
                        self.confirm_close_group(name, vec![pane.id], Vec::new());
                    }
                } else {
                    self.modal = Some(Modal::Confirm(if action == Action::CloseWorktree {
                        Confirm::CloseWorktree { selected: 2 }
                    } else {
                        Confirm::CloseSession
                    }));
                }
            }
            Action::NextWorktree | Action::PreviousWorktree => {
                if let Some((slot, workspace, session)) =
                    self.adjacent_tab(action == Action::NextWorktree)
                {
                    self.focus_tab(slot, workspace, session)?;
                }
            }
            Action::NextSession | Action::PreviousSession if self.project.tiled => {
                let current = (self.focused_index(), self.focused_session_index());
                if let Some((workspace, session)) = crate::tiles::adjacent(
                    &self.project,
                    &self.chat_strip,
                    current,
                    action == Action::NextSession,
                ) {
                    self.focus_tab(None, workspace, Some(session))?;
                }
            }
            Action::NextSession | Action::PreviousSession => {
                self.workspace_changed();
                if self.project.layout != LayoutMode::Full {
                    let other = !self.project.focus_secondary;
                    let index = if other {
                        self.project.secondary.unwrap_or(self.project.active)
                    } else {
                        self.project.active
                    };
                    let pane = self.project.workspaces[index]
                        .sessions
                        .get(self.project.pane_session(other));
                    if pane.is_none_or(|s| self.chat_strip.shows_session(s)) {
                        self.project.focus_secondary = other;
                    }
                } else {
                    let workspace = &self.project.workspaces[self.project.active];
                    let count = workspace.sessions.len();
                    let mut cycle = (1..=count).map(|step| {
                        let offset = if action == Action::NextSession {
                            step
                        } else {
                            count - step
                        };
                        (workspace.selected + offset) % count
                    });
                    if let Some(selected) =
                        cycle.find(|&i| self.chat_strip.shows_session(&workspace.sessions[i]))
                    {
                        self.select_session(selected);
                    }
                }
            }
            Action::FocusSession(index) => {
                let focused = self.focused_index();
                if let Some((selected, _)) = self.project.workspaces[focused]
                    .sessions
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| self.chat_strip.shows_session(s))
                    .nth(index)
                {
                    self.select_session(selected);
                }
            }
            Action::SplitVertical => self.split(LayoutMode::Vertical)?,
            Action::SplitHorizontal => self.split(LayoutMode::Horizontal)?,
            Action::CycleLayout if self.project.tiled => {
                self.project.tiled = false;
                self.workspace_changed();
            }
            Action::CycleLayout => match self.project.layout {
                LayoutMode::Full => self.split(LayoutMode::Vertical)?,
                LayoutMode::Vertical => {
                    self.workspace_changed();
                    self.project.layout = LayoutMode::Horizontal;
                }
                LayoutMode::Horizontal => self.full_width(),
            },
        }
        Ok(())
    }

    fn desktop_palette(&mut self, input: crate::desktop_frame::PaletteInput) -> Result<bool> {
        use crate::desktop_frame::PaletteAction;
        if matches!(input.action, PaletteAction::ExitNativeKeys) {
            if input.request == 0 && self.native_keys {
                self.action(Action::ToggleNative)?;
                return Ok(true);
            }
            return Ok(false);
        }
        if self.alert.is_some() || !self.interaction_visible {
            return Ok(false);
        }
        if let PaletteAction::Toolbar { target } = &input.action {
            if input.request != 0 || self.modal.is_some() {
                return Ok(false);
            }
            let Some(area) = crate::desktop_frame::toolbar_hit(self, target) else {
                return Ok(false);
            };
            return self.handle(Event::Input(crossterm::event::Event::Mouse(
                crossterm::event::MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: area.x + area.width / 2,
                    row: area.y,
                    modifiers: KeyModifiers::NONE,
                },
            )));
        }
        if self.native_keys {
            return Ok(false);
        }
        if matches!(input.action, PaletteAction::Open) && self.modal.is_none() {
            self.action(Action::Palette)?;
            return Ok(true);
        }
        let Some(Modal::Commands(palette)) = &mut self.modal else {
            return Ok(false);
        };
        if palette.request != input.request {
            return Ok(false);
        }
        let key = match input.action {
            PaletteAction::Open | PaletteAction::Toolbar { .. } | PaletteAction::ExitNativeKeys => {
                return Ok(false);
            }
            PaletteAction::Edit { query, revision } => {
                if revision <= palette.revision
                    || query.len() > 256
                    || query.chars().any(char::is_control)
                {
                    return Ok(false);
                }
                palette.revision = revision;
                palette.query = query;
                palette.filter();
                return Ok(true);
            }
            PaletteAction::Activate { query, label } => {
                if palette.query != query {
                    return Ok(false);
                }
                if let Some(label) = label {
                    let Some(row) = palette.matches.iter().position(|(s, _)| *s == label) else {
                        return Ok(false);
                    };
                    palette.selected = row;
                }
                KeyCode::Enter
            }
            PaletteAction::Next => KeyCode::Down,
            PaletteAction::Previous => KeyCode::Up,
            PaletteAction::First => KeyCode::Home,
            PaletteAction::Last => KeyCode::End,
            PaletteAction::Cancel => KeyCode::Esc,
            PaletteAction::Ask => KeyCode::F(1),
            PaletteAction::NativeKeys => {
                self.action(Action::ToggleNative)?;
                return Ok(true);
            }
        };
        self.modal_key(KeyEvent::new(key, KeyModifiers::NONE))?;
        Ok(true)
    }

    fn modal_key(&mut self, key: KeyEvent) -> Result<()> {
        // A held Enter can open a dialog. Only a fresh press accepts its choice.
        if key.kind == KeyEventKind::Repeat && key.code == KeyCode::Enter {
            return Ok(());
        }
        let Some(mut modal) = self.modal.take() else {
            return Ok(());
        };
        if let Modal::NewTab(picker) = modal {
            self.new_tab_key(picker, key);
            return Ok(());
        }
        if key.code == KeyCode::Esc && !matches!(modal, Modal::Overview(_) | Modal::Cleanup(_)) {
            self.restore_overview(&mut modal);
            if let Some(browser) = self.tool_dialog.take()
                && self.modal.is_none()
            {
                self.modal = Some(Modal::Overview(*browser));
            }
            return Ok(());
        }
        let mut retain = true;
        let result = (|| -> Result<()> {
            match &mut modal {
                Modal::Overview(overview) => {
                    if key.code == KeyCode::F(4) {
                        retain = false;
                    } else {
                        let action = overview.key(self, key);
                        retain = self.overview_action(action)?;
                        self.remember_overview(overview);
                    }
                }
                Modal::Cleanup(cleanup) => retain = self.cleanup_key(cleanup, key),
                Modal::StopService(dialog) => {
                    if key.kind == KeyEventKind::Press
                        && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
                    {
                        match key.code {
                            KeyCode::Char('y' | 'Y') => {
                                self.confirm_service_stop(dialog)?;
                                retain = false;
                            }
                            KeyCode::Char('n' | 'N') | KeyCode::Enter => retain = false,
                            _ => {}
                        }
                    }
                }
                Modal::Rename { target, input, .. } => match key.code {
                    KeyCode::Enter if !input.trim().is_empty() => {
                        self.finish_rename(target, input);
                        retain = false;
                    }
                    _ => edit_input(key, input, 96),
                },
                Modal::CloseGroup {
                    sessions,
                    empty_tabs,
                    viewers,
                    ..
                } => {
                    if key.kind == KeyEventKind::Press
                        && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
                    {
                        match key.code {
                            KeyCode::Char('y' | 'Y') => {
                                // Remove confirmed empty tabs before closing their neighbours,
                                // which can otherwise start a session in an empty replacement tab.
                                for tab in empty_tabs {
                                    let found = project_slots(&self.project, &self.saved_projects)
                                        .find_map(|(slot, p)| {
                                            p.workspaces
                                                .iter()
                                                .position(|w| {
                                                    w.instance == *tab && w.sessions.is_empty()
                                                })
                                                .map(|index| (slot, index))
                                        });
                                    if let Some((slot, index)) = found {
                                        self.close_tab(slot, index);
                                    }
                                }
                                for id in sessions {
                                    if let Some(target) =
                                        viewers.iter().find(|target| target.session == *id)
                                    {
                                        if let Err(error) = self.close_viewer(target) {
                                            self.show_error(format!("{error:#}"));
                                        }
                                    } else if let Some((slot, workspace, index)) =
                                        self.find_session(*id)
                                    {
                                        self.close_session(slot, workspace, index)?;
                                    }
                                }
                                retain = false;
                            }
                            KeyCode::Char('n' | 'N') | KeyCode::Enter => retain = false,
                            _ => {}
                        }
                    }
                }
                Modal::Loading { .. } | Modal::ClosingView { .. } => {}
                Modal::Removal { confirm, error, .. } => {
                    if error.is_some() && key.code == KeyCode::Enter {
                        self.modal = Some(Modal::Confirm(match confirm {
                            Confirm::CloseWorktree { .. } => Confirm::CloseWorktree { selected: 2 },
                            other => other.clone(),
                        }));
                        retain = false;
                    }
                }
                Modal::Settings(dialog) => {
                    if dialog.key(key) {
                        self.agent_override = None;
                        self.settings = dialog.draft.clone();
                        retain = false;
                    }
                }
                Modal::Intent(dialog) => match key.code {
                    KeyCode::F(1) => retain = false,
                    _ if key.code == KeyCode::F(2)
                        || keys::action(key) == Some(Action::Palette) =>
                    {
                        self.action(Action::Palette)?;
                        retain = false;
                    }
                    KeyCode::Enter if dialog.editable() && !dialog.input.trim().is_empty() => {
                        if matches!(dialog.input.trim(), "/setting" | "/settings") {
                            self.run_command(IntentCommand::Settings)?;
                            retain = false;
                        } else if !dialog.ask_enabled {
                            dialog.error = Some("Ask Crit requires OMP. Use /setting to enable it or Ctrl+Shift+P to open commands.".into());
                        } else {
                            dialog.submitted = true;
                            Self::start_intent(dialog, &self.tx);
                        }
                    }
                    _ if dialog.editable() => {
                        edit_input(key, &mut dialog.input, 4096);
                    }
                    _ => {}
                },
                Modal::Find(find) => match key.code {
                    KeyCode::Enter => find.step(key.modifiers.contains(KeyModifiers::SHIFT)),
                    KeyCode::Up => find.step(true),
                    KeyCode::Down => find.step(false),
                    _ if keys::action(key) == Some(Action::Find) => {
                        retain = key.kind != KeyEventKind::Press;
                    }
                    _ => find.edit(|query| edit_input(key, query, 256)),
                },
                Modal::ChatMenu(menu) => retain = self.chat_menu_key(menu, key)?,
                Modal::Commands(palette) => {
                    navigate(key, &mut palette.selected, palette.matches.len());
                    match key.code {
                        KeyCode::Enter => {
                            if let Some(&(_, command)) = palette.matches.get(palette.selected) {
                                if let Some(browser) = &palette.dashboard {
                                    let target = palette.target.as_ref().and_then(|target| target.resolve(self)).context("The selected session or workspace closed. Return to F4 and choose another.")?;
                                    let stay = self.overview_command(command, target)?;
                                    if stay {
                                        self.modal = palette.dashboard.take().map(Modal::Overview);
                                    } else {
                                        self.remember_overview(browser);
                                        // An explicit open/focus command moves to its destination.
                                        palette.dashboard = None;
                                    }
                                } else {
                                    self.run_command(command)?;
                                }
                                retain = false;
                            }
                        }
                        KeyCode::F(1) => {
                            self.open_intent()?;
                            retain = false;
                        }
                        _ if keys::action(key) == Some(Action::Palette) => {
                            retain = key.kind != KeyEventKind::Press;
                        }
                        _ => palette.edit(|query| edit_input(key, query, 256)),
                    }
                }
                Modal::NewTab(_) => unreachable!("new tab handles its own back navigation"),
                Modal::OpenProject(picker) => match picker.key(key) {
                    Ok(Some(ProjectSelection::Folder(path))) => {
                        self.choose_agent(AgentTarget::OpenProject { path })?;
                        retain = false;
                    }
                    Ok(_) => {}
                    Err(error) => self.show_error(format!("{error:#}")),
                },
                Modal::SwitchProject { selected } => {
                    navigate(key, selected, self.saved_projects.len());
                    if key.code == KeyCode::Enter && *selected < self.saved_projects.len() {
                        // A failure after the swap must not bring the picker back: its
                        // indices describe the order from before.
                        retain = false;
                        self.switch_project(*selected, None)?;
                    }
                }
                Modal::NewWorktree {
                    input,
                    split,
                    repository,
                    ..
                } => match key.code {
                    KeyCode::Enter if !input.trim().is_empty() => {
                        self.choose_agent(AgentTarget::NewWorktree {
                            repository: repository.clone(),
                            branch: input.trim().to_owned(),
                            split: *split,
                        })?;
                        retain = false;
                    }
                    _ => edit_input(key, input, 256),
                },
                Modal::ChooseAgent {
                    choices,
                    selected,
                    target,
                    folder,
                } => {
                    navigate(key, selected, choices.len());
                    if key.code == KeyCode::Enter {
                        self.accept_agent(target.clone(), choices[*selected])?;
                        if let Some(picker) = folder.take()
                            && let Some(Modal::Loading { retry, .. }) = &mut self.modal
                        {
                            *retry = Some(NavigationRetry::Folder(picker));
                        }
                        retain = false;
                    }
                }
                Modal::OpenWorktree {
                    trees,
                    selected,
                    agent,
                    project,
                } => {
                    navigate(key, selected, trees.len());
                    if key.code == KeyCode::Enter {
                        if let Some(picked) = trees.get(*selected) {
                            let opened = self.project.common_dir() == Some(project.as_path())
                                && self.project.workspaces.iter().any(|workspace| {
                                    workspace.tree.id == picked.id && !workspace.sessions.is_empty()
                                });
                            if agent.is_some() || opened {
                                self.open_checkout(project, picked, *agent)?;
                            } else {
                                self.choose_agent(AgentTarget::Checkout {
                                    project: project.clone(),
                                    tree: picked.clone(),
                                })?;
                            }
                        }
                        retain = false;
                    }
                }
                Modal::Split {
                    layout, selected, ..
                } => {
                    navigate(key, selected, 2);
                    if key.code == KeyCode::Enter {
                        if *selected == 0 {
                            self.modal = Some(Modal::NewWorktree {
                                request: self.new_request(),
                                repository: self.focused_repository()?,
                                input: String::new(),
                                split: Some(*layout),
                            });
                        } else if *selected == 1 {
                            self.split_terminal(*layout)?;
                        }
                        retain = false;
                    }
                }
                Modal::MoveJob(dialog) => self.move_key(dialog, key),
                Modal::Preview { urls, selected } => {
                    navigate(key, selected, urls.len());
                    if key.code == KeyCode::Enter {
                        if let Some((_, url)) = urls.get(*selected) {
                            self.open_link(url.clone())?;
                        }
                        retain = false;
                    }
                }
                Modal::Confirm(confirm) => {
                    if let Confirm::CloseWorktree { selected } = confirm {
                        navigate(key, selected, 3);
                    }
                    let confirm_key = key.kind == KeyEventKind::Press
                        && key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
                    let choice = match key.code {
                        KeyCode::Char('y' | 'Y') if confirm_key => Some(0),
                        KeyCode::Char('m' | 'M')
                            if confirm_key
                                && matches!(confirm, Confirm::Quit(_))
                                && self.offers_shutdown_handoff() =>
                        {
                            Some(1)
                        }
                        KeyCode::Char('n' | 'N') if confirm_key => Some(2),
                        KeyCode::Enter => match confirm {
                            Confirm::CloseWorktree { selected } => Some(*selected),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(choice @ (0 | 1)) = choice {
                        let index = self.focused_index();
                        match confirm {
                            Confirm::Quit(_) if choice == 1 => {
                                retain = false;
                                self.begin_shutdown_handoff(Duration::from_secs(600));
                                if !self.should_quit {
                                    self.show_alert(
                                        "Linked devices",
                                        "Handing off eligible chats before quitting.",
                                    );
                                }
                            }
                            Confirm::Quit(_) => self.should_quit = true,
                            Confirm::CloseWorktree { .. } if choice == 0 => {
                                retain = false;
                                if self.focused_session().is_some() {
                                    self.close_session(None, index, self.focused_session_index())?;
                                } else {
                                    self.close_workspace();
                                    if !self.should_quit {
                                        self.ensure_session(self.focused_index())?;
                                    }
                                }
                            }
                            Confirm::CloseSession => {
                                if self.focused_session().is_some() {
                                    self.close_session(None, index, self.focused_session_index())?;
                                }
                            }
                            Confirm::OverviewStop {
                                compose,
                                target,
                                path,
                                ..
                            } => {
                                let selected = target
                                    .resolve(self)
                                    .context("The selected workspace or session closed.")?;
                                let workspace =
                                    &self.overview_project(selected).workspaces[selected.workspace];
                                anyhow::ensure!(
                                    workspace.tree.path == *path,
                                    "The checkout moved. Review the action again."
                                );
                                if *compose {
                                    self.overview_stack(selected, true)?;
                                } else {
                                    self.check_target(selected, CheckOperation::Release)?;
                                }
                            }
                            Confirm::Fetch {
                                device, job, owner, ..
                            } => self.fetch_job(device, owner, job)?,
                            Confirm::StopEnvironment => {
                                self.check(index, CheckOperation::Release)?
                            }
                            Confirm::StopCompose => {
                                self.spawn_compose(None, index, "down", None)?;
                            }
                            Confirm::CloseWorktree { .. } | Confirm::RemoveWorktree { .. } => {
                                // The worktree pane names the checkout it deletes, which need
                                // not be the focused one, or have a tab at all.
                                let target = match confirm {
                                    Confirm::RemoveWorktree { tree: Some(tree) } => tree.clone(),
                                    _ => self.focused().tree.clone(),
                                };
                                let tree = target.id.clone();
                                let result = (|| -> Result<()> {
                                    let repository = self.git_repository()?.clone();
                                    anyhow::ensure!(
                                        !target.is_main,
                                        "This is the main checkout, not a linked worktree. Choose Yes to close the tab without deleting the repository."
                                    );
                                    self.queue_removal(repository, target)
                                })();
                                self.modal = Some(Modal::Removal {
                                    tree,
                                    confirm: confirm.clone(),
                                    error: result.err().map(|error| format!("{error:#}")),
                                });
                            }
                        }
                        retain = false;
                    } else if choice == Some(2) {
                        if let Some(browser) = self.tool_dialog.take() {
                            self.modal = Some(Modal::Overview(*browser));
                        }
                        retain = false;
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            if retain && self.modal.is_none() {
                self.modal = Some(modal);
            }
            return Err(error);
        }
        if !retain
            && let Some(Modal::ChooseAgent { folder, .. }) = &mut self.modal
            && let Modal::OpenProject(picker) = modal
        {
            *folder = Some(picker);
            return Ok(());
        }
        if !retain
            && let Modal::ChooseAgent {
                target:
                    AgentTarget::NewWorktree {
                        repository,
                        branch,
                        split,
                    },
                ..
            } = &modal
        {
            let origin = project_slots(&self.project, &self.saved_projects)
                .filter(|(_, project)| {
                    project.common_dir() == Some(repository.common_dir.as_path())
                })
                .flat_map(|(_, project)| &project.workspaces)
                .find(|workspace| workspace.tree.path == repository.root)
                .map(|workspace| workspace.tree.id.clone())
                .unwrap_or_else(|| repository.root.to_string_lossy().into_owned());
            let request = self.new_request();
            self.pending_creations.push_back((
                repository.common_dir.clone(),
                origin,
                Modal::NewWorktree {
                    request,
                    repository: repository.clone(),
                    input: branch.clone(),
                    split: *split,
                },
            ));
            return Ok(());
        }
        if retain {
            self.modal = Some(modal);
        } else if self.modal.is_none() && !self.should_quit {
            self.tool_dialog = None;
            self.restore_overview(&mut modal);
        }
        Ok(())
    }

    fn handle(&mut self, event: Event) -> Result<bool> {
        if self.modal.is_none() {
            self.tool_dialog = None;
        }
        if self.should_quit {
            return Ok(false);
        }
        if let Event::Input(input) = &event
            && let Some(changed) = self.resize_input(input)
        {
            return Ok(changed);
        }
        // Window focus reports leave dialogs, selections and scroll positions intact.
        // A divider's mouse release can land outside the window after focus is lost.
        match &event {
            Event::Input(crossterm::event::Event::FocusGained) => {
                let was_focused = self.window_focused;
                self.window_focused = true;
                // What changed in Git meanwhile shows now, not a poll later.
                self.request_metadata();
                if !was_focused {
                    self.request_window_colors();
                }
                return Ok(true);
            }
            // Refresh focus-dependent UI while the tab animation clock continues.
            Event::Input(crossterm::event::Event::FocusLost) => {
                self.window_focused = false;
                self.finish_split_drag();
                self.scroll_drag = None;
                self.selection.take_if(|selection| {
                    selection.dragging = false;
                    !selection.moved
                });
                self.release_mouse()?;
                if let Some(pointer) = self.modal.as_ref().and_then(Modal::picker_pointer) {
                    pointer.invalidate();
                }
                return Ok(true);
            }
            _ => {}
        }
        if self.alert.is_some() {
            match &event {
                Event::Input(crossterm::event::Event::Key(key))
                    if keys::action(*key) == Some(Action::ToggleNative) => {}
                Event::Input(crossterm::event::Event::Key(key))
                    if (key.code == KeyCode::Esc
                        || (self.interaction_visible && key.code == KeyCode::Enter))
                        && key.kind != KeyEventKind::Release =>
                {
                    self.alert = None;
                    return Ok(true);
                }
                Event::Input(crossterm::event::Event::Resize(..)) => {}
                Event::Input(_) => return Ok(false),
                _ => {}
            }
        }
        if !self.interaction_visible {
            match &event {
                Event::Input(crossterm::event::Event::Key(key))
                    if keys::action(*key) == Some(Action::ToggleNative) => {}
                Event::Input(crossterm::event::Event::Key(key))
                    if key.code == KeyCode::Esc && key.kind != KeyEventKind::Release =>
                {
                    self.modal = None;
                    return Ok(true);
                }
                Event::Input(crossterm::event::Event::Resize(_, _)) => {}
                Event::Input(_) => return Ok(false),
                _ => {}
            }
        }
        match event {
            Event::Input(crossterm::event::Event::Key(key)) => {
                // A key ends any drag; a selection or scrolled-back view may also change.
                let scroll_drag = self.scroll_drag.take().is_some();
                let split_drag = self.finish_split_drag();
                if key.kind == KeyEventKind::Release {
                    return Ok(false);
                }
                if key
                    .modifiers
                    .contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
                {
                    match key.code {
                        KeyCode::Char('c' | 'C') => {
                            if let Some(selection) = &self.selection
                                && selection.moved
                            {
                                self.clipboard.copy(selection.text(), &self.tx)?;
                            }
                            return Ok(false);
                        }
                        KeyCode::Char('v' | 'V') => {
                            // The text belongs to what has focus now, not to whatever has
                            // focus when the read finishes.
                            if let Some(target) = self.clipboard_target() {
                                self.clipboard.paste(target, &self.tx)?;
                            }
                            return Ok(false);
                        }
                        _ => {}
                    }
                }
                let selected = self.selection.take().is_some();
                let action = keys::action(key);
                if self.modal.is_none()
                    && key.modifiers.is_empty()
                    && let KeyCode::Char(ch @ ('r' | 'x')) = key.code
                    && let Some(pane) = self.focused_session()
                    && pane.remote_host.is_some()
                    && pane.state == AgentState::Exited
                {
                    if key.kind == KeyEventKind::Press {
                        self.exited_viewer_action(
                            pane.id,
                            if ch == 'r' {
                                ViewerAction::Reconnect
                            } else {
                                ViewerAction::Close
                            },
                        )?;
                    }
                } else if action == Some(Action::ToggleNative) {
                    if key.kind == KeyEventKind::Press {
                        self.action(Action::ToggleNative)?;
                    }
                } else if self.passthrough_keys() {
                    let scrolled = match self.focused_session() {
                        Some(session) => session.key(key)?,
                        None => false,
                    };
                    return Ok(scroll_drag || split_drag || selected || scrolled);
                } else if self.modal.is_some() {
                    self.modal_key(key)?;
                } else if let Some(action) = action {
                    self.action(action)?;
                } else if self
                    .focused_session()
                    .is_some_and(|session| session.pan_key(key))
                {
                    return Ok(true);
                } else {
                    // Every other key is the pane's, Ctrl+D too: an agent quits on it and a shell
                    // reads end of input, and the pane then closes as a Kitty window would (see
                    // `session_exited`).
                    //
                    // The program draws its answer, if any, through its own output; drawing now
                    // as well would put out a frame before the echo, and the echo would then wait
                    // out the frame interval.
                    let scrolled = match self.focused_session() {
                        Some(session) => session.key(key)?,
                        None => false,
                    };
                    return Ok(scroll_drag || split_drag || selected || scrolled);
                }
            }
            Event::Input(crossterm::event::Event::Paste(text)) => {
                let selected = self.selection.take().is_some();
                let split_drag = self.finish_split_drag();
                // Routed like keys: the terminal gets it in native mode or with no dialog,
                // even behind a progress dialog. Like a key, it draws through the program.
                if self.passthrough_keys() || self.modal.is_none() {
                    if let Some(session) = self.focused_session() {
                        let scrolled = session.paste(&text)?;
                        return Ok(selected || split_drag || scrolled);
                    }
                } else {
                    match &mut self.modal {
                        Some(Modal::Intent(dialog)) if dialog.editable() => {
                            paste_input(&mut dialog.input, &text, 4096);
                        }
                        Some(Modal::NewWorktree { input, .. }) => paste_input(input, &text, 256),
                        Some(Modal::Rename { input, .. }) => paste_input(input, &text, 96),
                        Some(Modal::OpenProject(picker)) => picker.paste(&text),
                        Some(Modal::NewTab(picker)) => picker.paste(&text),
                        Some(Modal::Find(find)) => {
                            find.edit(|query| paste_input(query, &text, 256))
                        }
                        Some(Modal::Commands(palette)) => {
                            palette.edit(|query| paste_input(query, &text, 256));
                        }
                        _ => {}
                    }
                }
            }
            Event::Input(crossterm::event::Event::Mouse(mouse))
                if matches!(self.modal, Some(Modal::ChatMenu(_))) =>
            {
                return self.chat_menu_mouse(mouse);
            }
            Event::Input(crossterm::event::Event::Mouse(mouse))
                if self.mouse_capture.is_none()
                    && self
                        .modal
                        .as_ref()
                        .and_then(Modal::picker_pointer)
                        .is_some() =>
            {
                let Some(key) = self
                    .modal
                    .as_mut()
                    .and_then(|modal| modal.picker_mouse_key(mouse))
                else {
                    return Ok(false);
                };
                self.modal_key(KeyEvent::new(key, KeyModifiers::NONE))?;
            }
            Event::Input(crossterm::event::Event::Mouse(mouse))
                if matches!(self.modal, Some(Modal::StopService(_))) =>
            {
                let Some(Modal::StopService(dialog)) = &self.modal else {
                    unreachable!()
                };
                let Some(key) = dialog.mouse(mouse) else {
                    return Ok(false);
                };
                self.modal_key(KeyEvent::new(key, KeyModifiers::NONE))?;
            }
            Event::Input(crossterm::event::Event::Mouse(mouse))
                if matches!(self.modal, Some(Modal::Cleanup(_))) =>
            {
                let Some(Modal::Cleanup(dialog)) = &mut self.modal else {
                    unreachable!()
                };
                let Some(key) = dialog.mouse(mouse) else {
                    return Ok(false);
                };
                self.modal_key(KeyEvent::new(key, KeyModifiers::NONE))?;
            }
            Event::Input(crossterm::event::Event::Mouse(mouse))
                if matches!(self.modal, Some(Modal::Overview(_))) =>
            {
                if mouse.kind == MouseEventKind::Moved {
                    return Ok(false);
                }
                if let Some(Modal::Overview(mut overview)) = self.modal.take() {
                    let action = overview.mouse(self, mouse);
                    match self.overview_action(action) {
                        Ok(true) => self.modal = Some(Modal::Overview(overview)),
                        Ok(false) => {
                            self.remember_overview(&overview);
                            if let Some(Modal::StopService(dialog)) = &mut self.modal {
                                dialog.click = Some((mouse.column, mouse.row, Instant::now()));
                            }
                        }
                        Err(error) => {
                            self.modal = Some(Modal::Overview(overview));
                            return Err(error);
                        }
                    }
                }
            }
            Event::Input(crossterm::event::Event::Mouse(mouse)) if self.modal.is_none() => {
                if matches!(mouse.kind, MouseEventKind::Down(_)) {
                    self.release_mouse()?;
                }
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && let Some((_, action)) = self
                        .chrome_hits
                        .iter()
                        .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
                    && self.native_keys == (*action == Action::ToggleNative)
                {
                    self.action(*action)?;
                    return Ok(true);
                }
                if let Some(drag) = self.split_drag {
                    if matches!(
                        mouse.kind,
                        MouseEventKind::Drag(MouseButton::Left)
                            | MouseEventKind::Up(MouseButton::Left)
                    ) {
                        if let Some(divider) =
                            self.split_dividers.iter().find(|d| d.cut == drag.cut)
                        {
                            let coord = drag.cut.axis.coordinate(mouse.column, mouse.row);
                            let offset = coord
                                .saturating_add(drag.offset)
                                .saturating_sub(divider.origin);
                            drag.cut.move_to(&mut self.project, divider.span, offset);
                        }
                        if matches!(mouse.kind, MouseEventKind::Up(_)) {
                            self.finish_split_drag();
                        }
                        return Ok(true);
                    }
                    if matches!(mouse.kind, MouseEventKind::Down(_)) {
                        self.finish_split_drag();
                    }
                }
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && let Some(divider) = self
                        .split_dividers
                        .iter()
                        .find(|d| d.hit(mouse.column, mouse.row, &self.panes))
                {
                    self.selection = None;
                    self.scroll_drag = None;
                    let axis = divider.cut.axis;
                    self.split_drag = Some(SplitDrag {
                        cut: divider.cut,
                        offset: axis.coordinate(divider.track.x, divider.track.y)
                            - axis.coordinate(mouse.column, mouse.row),
                    });
                    return Ok(true);
                }
                if self
                    .selection
                    .as_ref()
                    .is_some_and(|selection| selection.dragging)
                    && matches!(
                        mouse.kind,
                        MouseEventKind::Drag(MouseButton::Left)
                            | MouseEventKind::Up(MouseButton::Left)
                    )
                {
                    let selection = self.selection.as_mut().unwrap();
                    selection.update(mouse.column, mouse.row);
                    if matches!(mouse.kind, MouseEventKind::Up(_)) {
                        selection.dragging = false;
                        if selection.moved {
                            self.clipboard.copy(selection.text(), &self.tx)?;
                        } else {
                            let link = selection.link();
                            self.selection = None;
                            if let Some(uri) = link {
                                self.open_link(uri)?;
                            }
                        }
                    }
                    return Ok(true);
                }
                let cleared_selection = matches!(
                    mouse.kind,
                    MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                ) && self.selection.take().is_some();
                if let Some((id, grab)) = self.scroll_drag
                    && matches!(
                        mouse.kind,
                        MouseEventKind::Drag(MouseButton::Left)
                            | MouseEventKind::Up(MouseButton::Left)
                    )
                {
                    if let Some((session, bar)) = self.panes.iter().find_map(|pane| {
                        let workspace = self.project.workspaces.get(pane.workspace)?;
                        let session = workspace.sessions.get(pane.session)?;
                        (session.id == id).then_some((session, pane.scrollbar?))
                    }) {
                        session.scroll_to(bar.offset_at(mouse.row, grab));
                    }
                    if matches!(mouse.kind, MouseEventKind::Up(_)) {
                        self.scroll_drag = None;
                    }
                    return Ok(true);
                }
                if matches!(mouse.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_)) {
                    // A press that reached a program owns its drag and release wherever
                    // the pointer goes. A press Crit consumed leaves nothing to forward.
                    let Some(capture) = &mut self.mouse_capture else {
                        return Ok(false);
                    };
                    let (id, body) = (capture.session, capture.body);
                    capture.last = mouse;
                    if matches!(mouse.kind, MouseEventKind::Up(_)) {
                        self.mouse_capture = None;
                    }
                    self.forward_capture(mouse, id, body)?;
                    return Ok(true);
                }
                if let Some(area) = self.worktree_area
                    && area.contains((mouse.column, mouse.row).into())
                {
                    return Ok(self.worktree_mouse(mouse)? || cleared_selection);
                }
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && let Some((id, action)) = self
                        .panes
                        .iter()
                        .find_map(|pane| pane.viewer_controls?.hit(mouse.column, mouse.row))
                {
                    self.exited_viewer_action(id, action)?;
                    return Ok(true);
                }
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && self
                        .chat_strip
                        .filter_hit
                        .is_some_and(|rect| rect.contains((mouse.column, mouse.row).into()))
                {
                    self.open_chat_filter();
                    return Ok(true);
                }
                if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                    && let Some(&(_, chip)) = self
                        .chat_strip
                        .hits
                        .iter()
                        .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
                {
                    self.open_chat_chip(chip)?;
                    return Ok(true);
                }
                if let Some(hit) = self
                    .tab_hits
                    .iter()
                    .find(|hit| hit.area.contains((mouse.column, mouse.row).into()))
                {
                    if matches!(mouse.kind, crossterm::event::MouseEventKind::Down(_)) {
                        self.focus_tab(hit.project, hit.workspace, hit.session)?;
                        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                            self.reconnect_focused_viewer()?;
                        }
                    }
                } else if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                    && let Some(pane) = self.panes.iter().find(|pane| {
                        mouse.row < pane.body.y
                            && pane.area.contains((mouse.column, mouse.row).into())
                    })
                {
                    if self.project.tiled {
                        self.focus_tab(None, pane.workspace, Some(pane.session))?;
                    } else if self.project.focus_secondary != pane.secondary {
                        self.project.focus_secondary = pane.secondary;
                        self.state_dirty = true;
                    }
                    return Ok(true);
                } else if let Some(pane) = self.panes.iter().find(|p| {
                    p.body.contains((mouse.column, mouse.row).into())
                        || p.scrollbar
                            .is_some_and(|bar| bar.track.contains((mouse.column, mouse.row).into()))
                }) {
                    let (index, selected, secondary, body, scrollbar) = (
                        pane.workspace,
                        pane.session,
                        pane.secondary,
                        pane.body,
                        pane.scrollbar,
                    );
                    if self.project.tiled
                        && matches!(mouse.kind, MouseEventKind::Down(_))
                        && (self.focused_index(), self.focused_session_index()) != (index, selected)
                    {
                        self.focus_tab(None, index, Some(selected))?;
                    } else if !self.project.tiled
                        && matches!(mouse.kind, crossterm::event::MouseEventKind::Down(_))
                        && self.project.focus_secondary != secondary
                    {
                        self.project.focus_secondary = secondary;
                        self.state_dirty = true;
                    }
                    let workspace = &self.project.workspaces[index];
                    if let Some(session) = workspace.sessions.get(selected) {
                        if let Some(bar) = scrollbar.filter(|bar| {
                            bar.track.contains((mouse.column, mouse.row).into())
                                && (bar.track.x >= body.right()
                                    || bar.has_space(
                                        session.parser.lock().screen(),
                                        body,
                                        mouse.row,
                                        session,
                                    ))
                        }) {
                            match mouse.kind {
                                MouseEventKind::Down(MouseButton::Left) => {
                                    let grab =
                                        if bar.thumb.contains((mouse.column, mouse.row).into()) {
                                            mouse.row - bar.thumb.y
                                        } else {
                                            bar.thumb.height / 2
                                        };
                                    self.scroll_drag = Some((session.id, grab));
                                    session.scroll_to(bar.offset_at(mouse.row, grab));
                                }
                                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                                    let mut scroll = mouse;
                                    scroll.modifiers |= KeyModifiers::SHIFT;
                                    session.mouse(scroll, 0, mouse.row - body.y)?;
                                }
                                _ => {}
                            }
                        } else if mouse.kind == MouseEventKind::Down(MouseButton::Middle) {
                            self.clipboard
                                .paste(ClipboardTarget::Session(session.id), &self.tx)?;
                        } else if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                            let parser = session.parser.lock();
                            let selection =
                                session.selection(body, parser.screen(), mouse.column, mouse.row);
                            let select = parser.screen().mouse_protocol_mode()
                                == vt100::MouseProtocolMode::None
                                || mouse.modifiers.contains(KeyModifiers::CONTROL)
                                || selection.link().is_some();
                            drop(parser);
                            if select {
                                self.selection = Some(selection);
                            } else {
                                session.mouse(mouse, mouse.column - body.x, mouse.row - body.y)?;
                                self.mouse_capture = Some(MouseCapture {
                                    session: session.id,
                                    body,
                                    last: mouse,
                                });
                            }
                        } else {
                            session.mouse(mouse, mouse.column - body.x, mouse.row - body.y)?;
                            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                                self.mouse_capture = Some(MouseCapture {
                                    session: session.id,
                                    body,
                                    last: mouse,
                                });
                            }
                        }
                    }
                }
                if mouse.kind == MouseEventKind::Moved {
                    return Ok(false);
                }
            }
            Event::Input(crossterm::event::Event::Resize(cols, rows)) => {
                self.interaction_visible = cols >= 30 && rows >= 10;
                self.release_mouse()?;
                if let Some(pointer) = self.modal.as_ref().and_then(Modal::picker_pointer) {
                    pointer.invalidate();
                }
                self.panes.clear();
                self.worktree_area = None;
                self.scroll_drag = None;
                self.finish_split_drag();
                self.split_dividers.clear();
                self.selection = None;
                self.tab_hits.clear();
                self.chat_strip.hits.clear();
                self.chat_strip.filter_hit = None;
                match &mut self.modal {
                    Some(Modal::ChatMenu(menu)) => {
                        menu.bounds.set(Rect::default());
                        menu.list.set(Rect::default());
                        menu.actions.set(Default::default());
                    }
                    Some(Modal::Cleanup(cleanup)) => cleanup.clear_hits(),
                    Some(Modal::StopService(stop)) => stop.controls.set(Default::default()),
                    Some(Modal::Overview(overview)) => overview.invalidate_pointer(),
                    _ => {}
                }
                self.chrome_hits.clear();
                self.worktree_hits.clear();
            }
            // Pointer motion over a dialog changes nothing worth a frame.
            Event::Input(crossterm::event::Event::Mouse(mouse))
                if mouse.kind == MouseEventKind::Moved =>
            {
                return Ok(false);
            }
            // A dialog hides the pane, but a release still ends the drag its program began.
            Event::Input(crossterm::event::Event::Mouse(mouse))
                if matches!(mouse.kind, MouseEventKind::Up(_)) =>
            {
                if let Some(capture) = self.mouse_capture.take() {
                    self.forward_capture(mouse, capture.session, capture.body)?;
                }
            }
            Event::Input(_) => {}
            Event::WindowColors(colors) => {
                self.colors_pending = false;
                let changed = self.window_colors != colors;
                self.window_colors = colors;
                return Ok(changed);
            }
            Event::Metadata(listings) => return Ok(self.apply_metadata(listings)),
            Event::GeminiChatChanged {
                session,
                pid,
                identity,
            } => {
                if let Some((slot, workspace, index)) = self.find_session(session) {
                    let pane = &mut self.project_mut(slot).workspaces[workspace].sessions[index];
                    if pane.kind == "gemini"
                        && let Some(group) = pane.foreground_group()
                        && unsafe { libc::getpgid(pid as i32) } == group
                    {
                        pane.resume = Some(identity);
                    }
                    self.state_dirty = true;
                }
                return Ok(false);
            }
            Event::ClaudeChatChanged(id) => {
                self.state_dirty |= self.find_session(id).is_some();
                return Ok(false);
            }
            Event::ChatIdentity { session, identity } => {
                if identity.as_deref().is_none_or(crate::native_chat::is_uuid)
                    && let Some((slot, workspace, index)) = self.find_session(session)
                {
                    let pane = &mut self.project_mut(slot).workspaces[workspace].sessions[index];
                    if pane.kind == "shell" {
                        self.state_dirty = true;
                    } else if pane.kind == "codex" && pane.resume != identity {
                        pane.resume = identity;
                        self.state_dirty = true;
                    }
                }
                return Ok(false);
            }
            Event::Dirty(id) => {
                if matches!(&self.modal, Some(Modal::Find(find)) if find.session == id) {
                    // This pane is frozen while the search field has focus.
                    return Ok(false);
                }
                if let Some(Modal::Overview(browser)) = &self.modal {
                    return Ok(browser.preview_output(self, id));
                }
                return Ok(self.panes.iter().any(|p| {
                    self.project.workspaces[p.workspace]
                        .sessions
                        .get(p.session)
                        .is_some_and(|s| s.id == id)
                }));
            }
            Event::Exited {
                session,
                code,
                success,
                ran,
            } => self.session_exited(session, code, success, ran)?,
            Event::Clipboard { ty, data } => {
                clipboard::copy_encoded(&ty, &data).context("forwarding a pane's OSC 52 copy")?;
                return Ok(false);
            }
            Event::ClipboardText { target, result } => match result {
                Err(error) => self.show_error(error),
                Ok(text) => {
                    // The read took a while: paste only where it was asked for.
                    if self.clipboard_target() == Some(target) {
                        return self.handle(Event::Input(crossterm::event::Event::Paste(text)));
                    }
                    self.show_error(
                        "Clipboard paste dropped: focus changed before the clipboard answered.",
                    );
                }
            },
            Event::DesktopPalette(input) => return self.desktop_palette(input),
            Event::ProgramStatus(id) => {
                if let Some((slot, workspace, index)) = self.find_session(id) {
                    self.project_mut(slot).workspaces[workspace].sessions[index]
                        .refresh_program_status(false);
                }
            }
            Event::Agent(update, _received_at) => {
                let mut identity_changed = false;
                #[cfg(target_os = "linux")]
                let mut finished_turn = false;
                let mut shell_report = None;
                let publishing = self
                    .link
                    .as_ref()
                    .is_some_and(|link| link.publisher.is_some());
                for workspace in self.all_workspaces_mut() {
                    if let Some(session) = workspace
                        .sessions
                        .iter_mut()
                        .find(|s| s.id == update.session)
                    {
                        if session.alive.load(Ordering::Acquire) {
                            let resume = match update.resume {
                                integration::ResumeUpdate::Unknown => None,
                                integration::ResumeUpdate::Clear => Some(None),
                                integration::ResumeUpdate::Selected(identity) => {
                                    Some(Some(identity))
                                }
                            };
                            if let Some(resume) = resume {
                                identity_changed = session.resume != resume;
                                session.resume = resume;
                            }
                            #[cfg(target_os = "linux")]
                            {
                                finished_turn = update.state == AgentState::Idle
                                    && matches!(
                                        session.state,
                                        AgentState::Working | AgentState::Blocked
                                    );
                            }
                            // Only an actual turn completing notifies. Repeated idle reports
                            // preserve acknowledgment, and launch-ready shells/agents stay quiet.
                            session.completed = update.state == AgentState::Idle
                                && (session.completed
                                    || matches!(
                                        session.state,
                                        AgentState::Working | AgentState::Blocked
                                    ));
                            session.state = update.state;
                            session.message = update.message;
                            if publishing && session.kind == "shell" {
                                shell_report = Some(session.foreground_group());
                            }
                        }
                        break;
                    }
                }
                if let Some(group) = shell_report {
                    self.link_ids
                        .entry(update.session)
                        .or_default()
                        .reporting_group = group;
                }
                #[cfg(target_os = "linux")]
                if finished_turn {
                    self.end_check(update.session, Some(_received_at));
                }
                self.state_dirty |= identity_changed;
            }
            Event::IntentTargets { request, result } => {
                if let Some(Modal::Intent(dialog)) = &mut self.modal {
                    if dialog.request != request {
                        return Ok(false);
                    }
                    dialog.loading = false;
                    match result.and_then(|targets| {
                        serde_json::to_value(&targets)
                            .map(|value| (targets, value))
                            .map_err(|error| error.to_string())
                    }) {
                        Ok((targets, value)) => {
                            dialog.targets = targets;
                            Arc::make_mut(&mut dialog.context)["targets"] = value;
                            if dialog.submitted {
                                Self::start_intent(dialog, &self.tx);
                            }
                        }
                        Err(error) => {
                            dialog.submitted = false;
                            dialog.stale = true;
                            dialog.error = Some(format!(
                                "Could not load destinations: {error}. F2 opens manual controls."
                            ));
                        }
                    }
                }
            }
            Event::IntentResolved { request, result } => {
                if !matches!(&self.modal, Some(Modal::Intent(dialog)) if dialog.request == request && dialog.pending)
                {
                    return Ok(false);
                }
                let Some(Modal::Intent(mut dialog)) = self.modal.take() else {
                    return Ok(false);
                };
                dialog.pending = false;
                if let Some(worker) = dialog.worker.take() {
                    let _ = worker.join();
                }
                if dialog.context["focused_worktree"]["id"].as_str()
                    != Some(self.focused().tree.id.as_str())
                {
                    dialog.stale = true;
                    dialog.error = Some(
                        "The focused workspace changed. Close and reopen Ask Crit before retrying."
                            .into(),
                    );
                    self.modal = Some(Modal::Intent(dialog));
                    return Ok(true);
                }
                match result {
                    Ok(Plan::Clarify { question }) => {
                        Arc::make_mut(&mut dialog.conversation).push(serde_json::json!({
                            "role": "assistant", "content": question,
                        }));
                        dialog.input.clear();
                        self.modal = Some(Modal::Intent(dialog));
                    }
                    Ok(plan) => {
                        let creates_worktree = matches!(&plan, Plan::CreateWorktree { .. });
                        if let Err(error) = self.execute_intent(plan, &dialog.targets) {
                            dialog.error = Some(format!("{error:#}"));
                            Arc::make_mut(&mut dialog.conversation).pop();
                            self.modal = Some(Modal::Intent(dialog));
                        } else if creates_worktree {
                            self.pending_creations.push_back((
                                self.git_repository()?.common_dir.clone(),
                                self.focused().tree.id.clone(),
                                Modal::Intent(dialog),
                            ));
                        } else if let Some(Modal::Loading { retry, .. }) = &mut self.modal {
                            *retry = Some(NavigationRetry::Intent(dialog));
                        }
                    }
                    Err(error) => {
                        Arc::make_mut(&mut dialog.conversation).pop();
                        dialog.error = Some(error);
                        self.modal = Some(Modal::Intent(dialog));
                    }
                }
            }
            Event::Projects { request, projects } => {
                let picker = match &mut self.modal {
                    Some(Modal::NewTab(launcher)) => match &mut launcher.step {
                        NewTabStep::Folder(picker) if picker.request == request => {
                            launcher.pointer.invalidate();
                            Some(picker.as_mut())
                        }
                        _ => None,
                    },
                    Some(Modal::OpenProject(picker)) => Some(picker),
                    Some(Modal::ChooseAgent { folder, .. }) => folder.as_mut(),
                    Some(Modal::Loading {
                        retry: Some(NavigationRetry::Folder(picker)),
                        ..
                    }) => Some(picker),
                    _ => None,
                };
                if let Some(picker) = picker
                    && picker.request == request
                {
                    picker.set_projects(projects);
                }
            }
            Event::ProjectOpened {
                request,
                result,
                agent,
                fresh_tab,
            } => {
                if let Some(opening) = self.link_opens.remove(&request) {
                    self.open_for_peer(opening, result);
                    return Ok(true);
                }
                if matches!(&self.modal, Some(Modal::NewTab(picker)) if picker.opening == Some(request))
                {
                    let Some(Modal::NewTab(mut picker)) = self.modal.take() else {
                        unreachable!()
                    };
                    let opened = result.and_then(|project| {
                        self.open_project(project, agent, fresh_tab)
                            .map_err(|e| format!("{e:#}"))
                    });
                    if let Err(error) = opened {
                        picker.opening = None;
                        picker.error = Some(error);
                        picker.pointer.invalidate();
                        self.modal = Some(Modal::NewTab(picker));
                    } else {
                        self.tool_dialog = None;
                    }
                    return Ok(true);
                }
                let expected = matches!(
                    &self.modal,
                    Some(Modal::Loading { request: pending, .. }) if *pending == request
                );
                if !expected {
                    return Ok(false);
                }
                match result {
                    Ok(project) => self.open_project(project, agent, fresh_tab)?,
                    Err(error) => self.navigation_error(error),
                }
            }
            Event::Created {
                project,
                source,
                preparation_error,
                result,
                agent,
                split,
            } => {
                let pending = self
                    .pending_creations
                    .iter()
                    .position(|(origin, _, _)| origin == &project)
                    .and_then(|index| self.pending_creations.remove(index));
                match result {
                    Ok(tree) => {
                        self.workspace_changed();
                        self.note_tree(&project, &tree);
                        if self.project.common_dir() != Some(project.as_path()) {
                            if let Some(saved_index) = self
                                .saved_projects
                                .iter()
                                .position(|saved| saved.common_dir() == Some(project.as_path()))
                            {
                                let mut workspace = Workspace::new(tree);
                                workspace.source =
                                    preparation_error.as_ref().map(|_| source.clone());
                                let index = self.saved_projects[saved_index].workspaces.len();
                                self.saved_projects[saved_index].workspaces.push(workspace);
                                if let Some(agent) = agent {
                                    std::mem::swap(
                                        &mut self.project,
                                        &mut self.saved_projects[saved_index],
                                    );
                                    let result = self.spawn(index, agent.as_str(), None);
                                    std::mem::swap(
                                        &mut self.project,
                                        &mut self.saved_projects[saved_index],
                                    );
                                    result?;
                                }
                            }
                            if let Some(error) = preparation_error {
                                self.show_error(format!("Worktree created; local environment preparation failed: {error}"));
                            }
                            return Ok(true);
                        }
                        let index = if let Some(index) = self
                            .project
                            .workspaces
                            .iter()
                            .position(|w| w.tree.id == tree.id)
                        {
                            index
                        } else {
                            self.project.workspaces.push(Workspace::new(tree));
                            self.project.workspaces.last_mut().unwrap().source =
                                preparation_error.as_ref().map(|_| source);
                            self.project.workspaces.len() - 1
                        };
                        // A newer dialog describes the current focus; do not retarget it.
                        if self.modal.is_none()
                            && pending
                                .as_ref()
                                .is_none_or(|(_, origin, _)| *origin == self.focused().tree.id)
                        {
                            match split {
                                Some(layout) if index != self.focused_index() => {
                                    self.split_with(layout, index, true, agent)?;
                                }
                                _ => self.select_workspace(index, agent)?,
                            }
                        } else if let Some(agent) = agent {
                            self.spawn(index, agent.as_str(), None)?;
                        }
                        if let Some(error) = preparation_error {
                            self.show_error(format!("Worktree created; local environment preparation failed: {error}. Fix the files before requesting a check turn."));
                        }
                    }
                    Err(error) => {
                        let mut error = Some(error);
                        // A restored dialog could not be answered while the terminal owns the keys.
                        if !self.native_keys
                            && self.modal.is_none()
                            && self.project.common_dir() == Some(project.as_path())
                            && let Some((_, workspace, mut modal)) = pending
                            && self.focused().tree.id == workspace
                        {
                            if let Modal::Intent(dialog) = &mut modal {
                                Arc::make_mut(&mut dialog.conversation).pop();
                                dialog.error = error.take();
                            } else if let Modal::NewTab(picker) = &mut modal {
                                picker.error = error.take();
                                picker.pointer.invalidate();
                            }
                            self.modal = Some(modal);
                        }
                        if let Some(error) = error {
                            self.show_error(error);
                        }
                    }
                }
            }
            Event::Services { path, result } => {
                self.finish_service_job(&path, result);
                return Ok(matches!(
                    self.modal,
                    Some(Modal::Overview(_) | Modal::StopService(_))
                ));
            }
            Event::ChecksChanged(views) => self.checks = views,
            Event::CheckResult {
                tree,
                operation,
                prepared,
                result,
            } => {
                if prepared {
                    let changed = self
                        .all_workspaces_mut()
                        .find(|workspace| workspace.tree.id == tree)
                        .is_some_and(|workspace| workspace.source.take().is_some());
                    self.state_dirty |= changed;
                }
                match result {
                    Ok(Some(view)) => {
                        if operation == CheckOperation::Status {
                            let mut summary = format!("Project check: {:?}", view.phase);
                            if let Some(owner) = &view.active {
                                let _ = write!(
                                    summary,
                                    "\nOwner: {} ({})",
                                    owner.branch,
                                    owner.worktree.display()
                                );
                            }
                            for (index, entry) in view.queue.iter().enumerate() {
                                let _ = write!(
                                    summary,
                                    "\n{}. {} ({})",
                                    index + 1,
                                    entry.branch,
                                    entry.worktree.display()
                                );
                            }
                            if let Some(environment) = &view.environment {
                                let _ = write!(
                                    summary,
                                    "\n{}",
                                    environment_summary("Services", environment)
                                );
                            }
                            if let Some(error) = &view.error {
                                let _ = write!(summary, "\n{error}");
                            }
                            self.show_alert("Check environment", summary);
                        }
                    }
                    Ok(None) => self.show_alert(
                        "Check environment",
                        "No check turn has been requested for this project.",
                    ),
                    Err(error) => self.show_error(error),
                }
            }
            Event::Worktrees {
                request,
                project,
                result,
                agent,
            } => {
                let launch = matches!(&self.modal, Some(Modal::NewTab(picker)) if picker.worktree_request(&project, request));
                let standalone = self.project.common_dir() == Some(project.as_path())
                    && matches!(&self.modal, Some(Modal::Loading { request: pending, .. }) if *pending == request);
                if launch || standalone {
                    match result {
                        Ok(trees) => {
                            for tree in &trees {
                                self.note_tree(&project, tree);
                            }
                            if let Some(Modal::NewTab(picker)) = &mut self.modal {
                                picker.step = NewTabStep::Worktrees {
                                    request,
                                    trees: Some(trees),
                                    selected: 0,
                                };
                                picker.pointer.invalidate();
                            } else {
                                self.modal = Some(Modal::OpenWorktree {
                                    trees,
                                    selected: 0,
                                    agent,
                                    project,
                                });
                            }
                        }
                        Err(error) => {
                            if let Some(Modal::NewTab(picker)) = &mut self.modal {
                                picker.step = NewTabStep::Destinations;
                                picker.error = Some(error);
                                picker.pointer.invalidate();
                            } else {
                                self.navigation_error(error);
                            }
                        }
                    }
                }
            }
            Event::Removed {
                tree,
                result,
                scratch,
            } => {
                self.pending_removals.remove(&tree);
                let cleanup = self.finish_cleanup(&tree, &result);
                match result {
                    Ok(()) => {
                        self.workspace_changed();
                        // The progress dialog is this removal's, whichever tab (if any) held the
                        // checkout, and the pane stops listing it now instead of at the next poll.
                        if matches!(&self.modal, Some(Modal::Removal { tree: pending, .. }) if *pending == tree)
                        {
                            self.modal = None;
                        }
                        for project in
                            std::iter::once(&mut self.project).chain(&mut self.saved_projects)
                        {
                            project.trees.retain(|listed| listed.id != tree);
                        }
                        if let Some(index) = self
                            .project
                            .workspaces
                            .iter()
                            .position(|w| w.tree.id == tree)
                        {
                            let removed_focus = index == self.focused_index();
                            if removed_focus && !cleanup {
                                self.modal = None;
                            }
                            self.close_tab(None, index);
                            if removed_focus && !self.should_quit {
                                self.ensure_session(self.focused_index())?;
                            }
                        } else if let Some((project, index)) = self
                            .saved_projects
                            .iter()
                            .enumerate()
                            .find_map(|(project, saved)| {
                                saved
                                    .workspaces
                                    .iter()
                                    .position(|w| w.tree.id == tree)
                                    .map(|index| (project, index))
                            })
                        {
                            self.close_tab(Some(project), index);
                        }
                        if let Some(error) = scratch {
                            self.show_error(format!("Its scratch stays in the sandbox: {error}"));
                        }
                    }
                    Err(error) => {
                        if let Some(workspace) =
                            self.all_workspaces_mut().find(|w| w.tree.id == tree)
                        {
                            workspace.removing = false;
                        }
                        if let Some(Modal::Removal {
                            tree: pending,
                            error: failure,
                            ..
                        }) = &mut self.modal
                            && *pending == tree
                        {
                            *failure = Some(error);
                        } else {
                            self.show_error(error);
                        }
                    }
                }
            }
            Event::SandboxCleaned(result) => {
                self.sandbox_cleaning = false;
                if let Err(error) = result {
                    self.show_error(error);
                } else {
                    return Ok(false);
                }
            }
            Event::HandoffPrepared { job, result } => self.handoff_prepared(job, result),
            Event::DrainOnShutdown => self.begin_shutdown_handoff(Duration::from_secs(25)),
            Event::LinkedJobsChanged => return Ok(self.refresh_link_jobs()),
            Event::LinkOffloaded { token, result } => self.link_offloaded(token, result),
            Event::ViewClosed(session) => {
                if let Some((slot, workspace, index)) = self.find_session(session) {
                    self.project_mut(slot).workspaces[workspace].sessions[index].viewer_left();
                }
            }
            Event::Error(error) => self.show_error(error),
            Event::Shutdown => {
                if self.link.as_ref().is_none_or(|w| w.drain.is_none()) {
                    self.should_quit = true;
                }
            }
        }
        Ok(true)
    }
}

fn project_path(input: &str, base: &Path) -> Result<PathBuf> {
    if input == "~" || input.starts_with("~/") {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Ok(PathBuf::from(home).join(input.strip_prefix("~/").unwrap_or("")))
    } else {
        Ok(base.join(input))
    }
}

/// Canonical existing directory, or an error naming the problem.
fn folder(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize().context("resolve folder")?;
    anyhow::ensure!(path.is_dir(), "choose a folder, not a file");
    Ok(path)
}

/// Last path component with control characters removed; empty for `/`.
fn folder_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

/// The project's display name: its main checkout's folder. A bare repository has no checkout,
/// so its entry is the repository itself (`myapp/.bare`, `app.git`), which is named after the
/// folder that holds it instead.
fn project_name(main_tree: &Path, common_dir: &Path) -> String {
    let name = folder_name(main_tree);
    if main_tree != common_dir {
        return name;
    }
    if name.starts_with('.') {
        return main_tree
            .parent()
            .map(folder_name)
            .filter(|parent| !parent.is_empty())
            .unwrap_or(name);
    }
    match name.strip_suffix(".git") {
        Some(stem) if !stem.is_empty() => stem.to_owned(),
        _ => name,
    }
}

fn edit_input(key: KeyEvent, input: &mut String, limit: usize) {
    match key.code {
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => input.clear(),
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && !c.is_control()
                && input.len() + c.len_utf8() <= limit =>
        {
            input.push(c)
        }
        KeyCode::Backspace => {
            input.pop();
        }
        _ => {}
    }
}

fn paste_input(input: &mut String, text: &str, limit: usize) {
    for c in text.chars() {
        // Pasted line breaks and tabs become one space, so lines do not run together.
        let c = if !c.is_control() {
            c
        } else if c.is_whitespace() && !input.is_empty() && !input.ends_with(' ') {
            ' '
        } else {
            continue;
        };
        if input.len() + c.len_utf8() > limit {
            break;
        }
        input.push(c);
    }
}

fn navigate(key: KeyEvent, selected: &mut usize, count: usize) {
    if count == 0 {
        return;
    }
    match key.code {
        KeyCode::Down | KeyCode::Tab => *selected = (*selected + 1) % count,
        KeyCode::Up | KeyCode::BackTab => *selected = (*selected + count - 1) % count,
        KeyCode::Home => *selected = 0,
        KeyCode::End => *selected = count - 1,
        _ => {}
    }
}

/// Serializes an intent destination's path as UTF-8 text; invalid bytes become U+FFFD.
fn lossy_path<S: serde::Serializer>(
    path: &Path,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

fn intent_targets(
    base: &Path,
    repository: Option<&worktree::Repository>,
    known_projects: &[PathBuf],
) -> Result<Vec<IntentTarget>> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let discovered = worktree::projects(base, home.as_deref());
    let mut trees = repository
        .map(worktree::list)
        .transpose()?
        .unwrap_or_default();
    // A bare repository, or a checkout deleted outside Crit, is not a place to open.
    trees.retain(Worktree::is_checkout);
    Ok(ranked_intent_targets(trees, known_projects, discovered))
}

/// Request bytes one destination costs beyond its name and path: keys, quotes, id, branch.
const INTENT_TARGET_OVERHEAD: usize = 60;
/// What the destinations may take of the interpreter's 64 KiB request cap; the context and
/// conversation need the rest.
const INTENT_TARGET_BUDGET: usize = 48 * 1024;

/// Destinations for Ask Crit, most relevant first: the active repository's worktrees, the
/// open projects, then the discovered ones. Discovered projects stop at the byte budget, so
/// a huge scan cannot make every request exceed the cap.
fn ranked_intent_targets(
    trees: Vec<Worktree>,
    known: &[PathBuf],
    mut discovered: Vec<PathBuf>,
) -> Vec<IntentTarget> {
    let mut targets = Vec::with_capacity(trees.len() + known.len() + discovered.len());
    let mut bytes = 0;
    for tree in trees {
        bytes += tree.path.as_os_str().len() + 2 * tree.branch.len() + INTENT_TARGET_OVERHEAD;
        targets.push(IntentTarget {
            id: targets.len(),
            kind: "worktree",
            name: tree.branch.clone(),
            path: tree.path,
            branch: Some(tree.branch),
        });
    }
    let mut open = known.to_vec();
    open.sort();
    open.dedup();
    discovered.retain(|path| open.binary_search(path).is_err());
    let projects = open
        .into_iter()
        .map(|path| (path, false))
        .chain(discovered.into_iter().map(|path| (path, true)));
    for (path, trimmed) in projects {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let cost = path.as_os_str().len() + name.len() + INTENT_TARGET_OVERHEAD;
        if trimmed && bytes + cost > INTENT_TARGET_BUDGET {
            break;
        }
        bytes += cost;
        targets.push(IntentTarget {
            id: targets.len(),
            kind: "project",
            name,
            path,
            branch: None,
        });
    }
    targets
}

fn prepare_local_environment(source: &Path, target: &Worktree) -> Result<()> {
    let repository = worktree::discover(source)?;
    let source = crate::selected_tree(&repository, source)?;
    compose::prepare_local_files(&source, target)
}

fn check_event(
    tree: Worktree,
    operation: CheckOperation,
    owner: Option<checks::Owner>,
    source: Option<PathBuf>,
) -> Event {
    let mut prepared = false;
    let result = (|| -> Result<Option<checks::View>> {
        if matches!(operation, CheckOperation::Request | CheckOperation::Rebuild)
            && let Some(source) = source
        {
            if source.try_exists().unwrap_or(true) {
                prepare_local_environment(&source, &tree)?;
            }
            prepared = true;
        }
        match operation {
            CheckOperation::Status => checks::status(&tree.path),
            CheckOperation::Request => {
                checks::enqueue(&tree.path, owner.context("missing check owner")?).map(Some)
            }
            CheckOperation::Release => {
                checks::release(&tree.path, &owner.context("missing check owner")?).map(Some)
            }
            CheckOperation::Rebuild => {
                checks::restart(&tree.path, &owner.context("missing check owner")?).map(Some)
            }
        }
    })();
    Event::CheckResult {
        tree: tree.id,
        operation,
        prepared,
        result: result.map_err(|error| format!("{error:#}")),
    }
}

/// Runs queued filesystem jobs; long-lived check operations run independently.
fn start_worker(tx: SyncSender<Event>, sandbox: Option<Sandbox>) -> Result<SyncSender<Job>> {
    let (jobs, rx) = mpsc::sync_channel(16);
    std::thread::Builder::new()
        .name("commands".into())
        .spawn(move || {
            // Polls list a repository again only after something Git would list changed.
            let mut listing_cache = worktree::ListingCache::default();
            while let Ok(job) = rx.recv() {
                let event = match job {
                    Job::ReadWindowColors => Event::WindowColors(kitty::window_colors()),
                    Job::Projects { request, base } => {
                        let home = std::env::var_os("HOME").map(PathBuf::from);
                        let projects = worktree::projects(&base, home.as_deref());
                        Event::Projects { request, projects }
                    }
                    Job::IntentTargets {
                        request,
                        base,
                        repository,
                        known_projects,
                    } => Event::IntentTargets {
                        request,
                        result: intent_targets(&base, repository.as_ref(), &known_projects)
                            .map_err(|error| format!("{error:#}")),
                    },
                    Job::OpenProject {
                        request,
                        path,
                        agent,
                        fresh_tab,
                    } => Event::ProjectOpened {
                        request,
                        result: Project::open(&path).map_err(|e| format!("{e:#}")),
                        agent,
                        fresh_tab,
                    },
                    Job::Create {
                        repository,
                        branch,
                        base,
                        agent,
                        split,
                    } => {
                        let result = worktree::create(&repository, &branch, base.as_deref())
                            .map_err(|error| format!("{error:#}"));
                        let preparation_error = result.as_ref().ok().and_then(|tree| {
                            prepare_local_environment(&repository.root, tree)
                                .err()
                                .map(|error| format!("{error:#}"))
                        });
                        Event::Created {
                            result,
                            preparation_error,
                            source: repository.root,
                            project: repository.common_dir,
                            agent,
                            split,
                        }
                    }
                    Job::List {
                        request,
                        repository,
                        agent,
                    } => Event::Worktrees {
                        request,
                        agent,
                        result: worktree::list(&repository)
                            .map(|mut trees| {
                                trees.retain(Worktree::is_checkout);
                                trees
                            })
                            .map_err(|e| format!("{e:#}")),
                        project: repository.common_dir,
                    },
                    Job::RefreshMetadata(repositories) => {
                        let mut listings = Vec::new();
                        for repository in repositories {
                            // Checkout can temporarily make Git metadata unreadable.
                            // Keep the previous labels and retry silently.
                            // An unchanged repository is left out: its labels stand.
                            if let Ok(Some(found)) = listing_cache.refresh(&repository) {
                                listings.push((repository.common_dir, found));
                            }
                        }
                        // Sent even when empty: it ends the poll (`metadata_pending`).
                        Event::Metadata(listings)
                    }
                    Job::Remove { repository, tree } => {
                        let result = (|| -> Result<()> {
                            let _guard = checks::removal_guard(&repository, &tree)?;
                            worktree::remove(&repository, &tree)
                        })();
                        // The checkout's scratch has nothing left to serve. One that stays only
                        // warns: the checkout itself is gone.
                        let scratch = match (&result, &sandbox) {
                            (Ok(_), Some(sandbox)) => sandbox
                                .remove_workspace(&tree.path)
                                .err()
                                .map(|error| error.to_string()),
                            _ => None,
                        };
                        Event::Removed {
                            tree: tree.id,
                            result: result.map_err(|e| format!("{e:#}")),
                            scratch,
                        }
                    }
                    Job::Check { tree, operation, owner, source } => {
                        let id = tree.id.clone();
                        let check_tx = tx.clone();
                        match std::thread::Builder::new()
                            .name("project-check".into())
                            .spawn(move || {
                                let _ = check_tx.send(check_event(tree, operation, owner, source));
                            })
                        {
                            Ok(_) => continue,
                            Err(error) => Event::CheckResult {
                                tree: id,
                                operation,
                                prepared: false,
                                result: Err(format!("could not start the check operation: {error}")),
                            },
                        }
                    }
                    Job::CleanSandbox { open } => match &sandbox {
                        // A pass walks all the scratch there is: other jobs must not queue
                        // behind it. `App::sandbox_cleaning` keeps it to one at a time.
                        Some(sandbox) => {
                            let cleaner = sandbox.clone();
                            let cleaned_tx = tx.clone();
                            match std::thread::Builder::new()
                                .name("sandbox".into())
                                .spawn(move || {
                                    // It must never compete with a game or the agents.
                                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                                    sandbox::idle_priority();
                                    let report = cleaner.pass(&open);
                                    let _ = cleaned_tx.send(Event::SandboxCleaned(report));
                                }) {
                                Ok(_) => continue,
                                Err(error) => Event::SandboxCleaned(Err(format!(
                                    "The sandbox could not be cleaned: no thread could start: {error}"
                                ))),
                            }
                        }
                        // Never queued without one; the report still ends the pass.
                        None => Event::SandboxCleaned(Ok(sandbox::CleanReport::default())),
                    },
                };
                if tx.send(event).is_err() {
                    break;
                }
            }
        })?;
    Ok(jobs)
}

/// Set while a `TerminalGuard` holds the terminal, so the panic hook and the guard restore it
/// exactly once: a second `?1049l` would move the cursor back over the panic message, and a
/// second `PopKeyboardEnhancementFlags` would pop the shell's own keyboard mode.
static TERMINAL_OWNED: AtomicBool = AtomicBool::new(false);
static TMUX_KEYBOARD: AtomicBool = AtomicBool::new(false);

struct TerminalGuard {
    outer_keys: OuterKeys,
}
impl TerminalGuard {
    fn enter(outer_keys: OuterKeys) -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        TMUX_KEYBOARD.store(std::env::var_os("TMUX").is_some(), Ordering::Release);
        TERMINAL_OWNED.store(true, Ordering::Release);
        let guard = Self { outer_keys };
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            // Focus reports let a window without focus draw and poll less: `App::window_focused`.
            EnableFocusChange,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        if TMUX_KEYBOARD.load(Ordering::Acquire) {
            // tmux uses modifyOtherKeys mode 2 to preserve Ctrl+Shift and Ctrl+Tab.
            // Its extended-keys-format must be csi-u for crossterm to decode the keys.
            io::stdout().write_all(b"\x1b[>4;2m")?;
            io::stdout().flush()?;
        }
        guard.outer_keys.enter()?;
        Ok(guard)
    }

    /// Hands the terminal back. Only the first call does anything.
    fn restore(outer_keys: &OuterKeys) {
        if !TERMINAL_OWNED.swap(false, Ordering::AcqRel) {
            return;
        }
        let keys_result = outer_keys.leave();
        if TMUX_KEYBOARD.swap(false, Ordering::AcqRel) {
            let _ = io::stdout().write_all(b"\x1b[>4m");
        }
        let _ = execute!(
            io::stdout(),
            PopKeyboardEnhancementFlags,
            // Left on, every focus change would type `^[[I` or `^[[O` into the shell.
            DisableFocusChange,
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = crossterm::terminal::disable_raw_mode();
        if let Err(error) = keys_result {
            let _ = writeln!(io::stderr().lock(), "{error:#}");
        }
        let _ = io::stdout().flush();
    }
}
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        Self::restore(&self.outer_keys);
    }
}

/// Restores the terminal before the default hook prints a UI-thread panic. Otherwise the
/// message lands on the alternate screen, which leaving it discards. Panics on other threads
/// keep the previous behavior, so the UI stays usable after them.
fn install_panic_hook(outer_keys: OuterKeys) {
    let ui = std::thread::current().id();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            TerminalGuard::restore(&outer_keys);
        }
        previous(info);
    }));
}

/// Where ratatui writes the outer terminal's frames: one buffer, which `draw_frame` sends to
/// stdout in a single `write(2)`. Written to stdout itself, a frame would go out in up to 30
/// pieces, each a wake-up and a partial parse for the outer terminal: stdout's `LineWriter`
/// passes bytes on every 1 KiB, and the backend flushes after each cursor command. So `flush`
/// keeps the bytes, and only `draw_frame` sends them. It leaves the buffer empty, so that what
/// `TerminalGuard` and `kitty` write to stdout directly between frames keeps its order. Clones
/// share the buffer, as ratatui keeps its backend's writer to itself.
#[derive(Clone, Default)]
struct FrameWriter(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl FrameWriter {
    /// Sends what was written to stdout at once and empties the buffer, keeping its capacity.
    /// It is emptied even when the write fails, so that no stale bytes lead the next frame.
    fn send(&self) -> io::Result<()> {
        let mut frame = self.0.borrow_mut();
        let mut stdout = io::stdout().lock();
        let sent = stdout.write_all(&frame).and_then(|()| stdout.flush());
        frame.clear();
        sent
    }
}

impl Write for FrameWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The outer terminal's size, read with one `ioctl` on stdout, which `run` has checked is a
/// terminal. crossterm's `terminal::size` opens and closes `/dev/tty` around the same `ioctl`,
/// and a full-screen ratatui viewport calls it on every frame, so `run` gives its terminal a
/// fixed viewport, which `draw_frame` fits to this size.
fn window_size() -> io::Result<ratatui::layout::Size> {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(ratatui::layout::Size::new(size.ws_col, size.ws_row))
}

// Only consulted after terminal I/O fails, when EOF can race the shutdown notification.
fn terminal_closed() -> bool {
    let mut fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe {
        libc::poll(&mut fd, 1, 0) > 0
            && fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
    }
}

fn draw_current_frame(
    terminal: &mut Terminal<CrosstermBackend<FrameWriter>>,
    output: &FrameWriter,
    render: impl FnOnce(&mut ratatui::Frame),
) -> Result<bool> {
    match window_size()
        .map_err(anyhow::Error::from)
        .and_then(|size| draw_frame(terminal, output, size, render))
    {
        Ok(()) => Ok(true),
        Err(_) if terminal_closed() => Ok(false),
        Err(error) => Err(error),
    }
}

/// Draws one frame on the real terminal as a single synchronized update (DEC mode 2026), so
/// that Kitty never paints it half written. Terminals without the mode ignore it. `output` is
/// the writer of `terminal`'s backend; the whole frame leaves in one write. `size` is the
/// terminal's, from `window_size`: when it has changed, the viewport is resized and cleared, as
/// a full-screen one resizes itself, so that the frame is drawn whole and nothing of the last
/// one stays.
fn draw_frame(
    terminal: &mut Terminal<CrosstermBackend<FrameWriter>>,
    output: &FrameWriter,
    size: ratatui::layout::Size,
    render: impl FnOnce(&mut ratatui::Frame),
) -> Result<()> {
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let area = Rect::from(size);
    let fitted = if terminal.get_frame().area() == area {
        Ok(())
    } else {
        terminal.resize(area)
    };
    let drawn = fitted.and_then(|()| terminal.draw(render).map(drop));
    // Ended even when drawing failed, so the terminal is not left waiting out its timeout.
    queue!(terminal.backend_mut(), EndSynchronizedUpdate)?;
    output.send()?;
    drawn?;
    Ok(())
}

/// Keeps startup responsive while updates finish, before any restored or fresh agent is spawned.
/// Quitting leaves an installer alone, held to its existing process deadline.
fn finish_startup_updates(
    terminal: &mut Terminal<CrosstermBackend<FrameWriter>>,
    output: &FrameWriter,
    rx: &mpsc::Receiver<Event>,
    mut checks: updates::Checks,
    warnings: &mut Vec<String>,
    window_focused: &mut bool,
) -> Result<bool> {
    const FRAME_MS: u64 = 80;
    let started = Instant::now();
    let mut drawn_step = None;
    loop {
        warnings.extend(checks.poll());
        if !checks.is_running() {
            return Ok(true);
        }
        let step = (started.elapsed().as_millis() / u128::from(FRAME_MS)) as u64;
        if drawn_step != Some(step) {
            if !draw_current_frame(terminal, output, |frame| {
                ui::draw_startup_updates(frame, (step % 24) as usize);
            })? {
                return Ok(false);
            }
            drawn_step = Some(step);
        }
        let next_frame = Duration::from_millis((step + 1) * FRAME_MS);
        match rx.recv_timeout(next_frame.saturating_sub(started.elapsed())) {
            Ok(Event::Shutdown | Event::DrainOnShutdown)
            | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(false),
            Ok(Event::Input(crossterm::event::Event::Key(key)))
                if key.kind != KeyEventKind::Release =>
            {
                if matches!(key.code, KeyCode::Esc | KeyCode::F(10))
                    || (key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL))
                {
                    return Ok(false);
                }
            }
            Ok(Event::Input(crossterm::event::Event::Resize(..))) => drawn_step = None,
            Ok(Event::Input(crossterm::event::Event::FocusGained)) => *window_focused = true,
            Ok(Event::Input(crossterm::event::Event::FocusLost)) => *window_focused = false,
            Ok(Event::Error(error)) => warnings.push(error),
            _ => {}
        }
    }
}

/// The chooser shown at startup when nothing reopens. `window_focused` follows the focus reports
/// that arrive while it shows, so that the workspace it opens knows whether anyone is looking.
// Each parameter is one thing the chooser needs; a parameter struct would only move the list.
#[expect(clippy::too_many_arguments)]
fn choose_project(
    terminal: &mut Terminal<CrosstermBackend<FrameWriter>>,
    output: &FrameWriter,
    rx: &mpsc::Receiver<Event>,
    tx: &SyncSender<Event>,
    jobs: &SyncSender<Job>,
    path: &Path,
    settings: &Settings,
    startup_error: Option<&str>,
    unsaved_window: bool,
    outer_keys: &OuterKeys,
    native_keys: &mut bool,
    window_focused: &mut bool,
) -> Result<Option<(Project, bool)>> {
    let launch_path = std::env::current_dir().context("the current folder no longer exists")?;
    let base = if path.is_dir() {
        path.to_path_buf()
    } else {
        launch_path.clone()
    };
    let mut error = startup_error.map(str::to_owned);
    let mut picker = ProjectPicker::new(settings.project_root(&base), jobs, 0)?;
    let mut dialogs = crate::dialog_size::DialogSizes::default();
    picker.terminal_path = Some(launch_path.clone());
    let mut interaction_visible = true;
    // Drawn again only after an event it handles: mouse capture reports every pointer move,
    // and the chooser shows nothing of the pointer.
    let mut redraw = true;
    loop {
        if redraw
            && !draw_current_frame(terminal, output, |frame| {
                let bounds = frame.area();
                interaction_visible = bounds.width >= 30 && bounds.height >= 10;
                dialogs.begin(if error.is_some() {
                    crate::dialog_size::Layer::Alert
                } else {
                    crate::dialog_size::Layer::Standalone
                });
                ui::draw_project_chooser(
                    frame,
                    &dialogs,
                    &picker,
                    error.as_deref(),
                    *native_keys,
                    unsaved_window,
                );
            })?
        {
            return Ok(None);
        }
        redraw = true;
        let event = rx.recv()?;
        let layer = if error.is_some() {
            crate::dialog_size::Layer::Alert
        } else {
            crate::dialog_size::Layer::Standalone
        };
        if let Event::Input(input) = &event
            && let Some(changed) = dialogs.input(layer, input)
        {
            redraw = changed;
            continue;
        }
        let event = match event {
            Event::Input(crossterm::event::Event::Mouse(mouse))
                if interaction_visible && error.is_none() =>
            {
                let Some(key) = picker.mouse_key(mouse) else {
                    redraw = false;
                    continue;
                };
                Event::Input(crossterm::event::Event::Key(KeyEvent::new(
                    key,
                    KeyModifiers::NONE,
                )))
            }
            event => event,
        };
        match event {
            Event::Input(crossterm::event::Event::Key(key))
                if key.kind != KeyEventKind::Release =>
            {
                if error.is_some() && !matches!(key.code, KeyCode::F(10) | KeyCode::F(12)) {
                    if key.code == KeyCode::Esc
                        || (interaction_visible && key.code == KeyCode::Enter)
                    {
                        error = None;
                    }
                    continue;
                }
                match key.code {
                    KeyCode::Esc | KeyCode::F(10) => return Ok(None),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(None);
                    }
                    KeyCode::F(12) if key.modifiers.is_empty() => {
                        if key.kind == KeyEventKind::Press {
                            match outer_keys.set_native(!*native_keys, tx) {
                                Ok(()) => *native_keys = !*native_keys,
                                Err(failure) => error = Some(format!("{failure:#}")),
                            }
                        }
                    }
                    _ if !interaction_visible => {}
                    _ => match picker.key(key) {
                        Ok(Some(ProjectSelection::Terminal)) => {
                            return Ok(Some((Project::terminal(&launch_path)?, true)));
                        }
                        Ok(Some(ProjectSelection::Folder(path))) => {
                            match jobs
                                .try_send(Job::OpenProject {
                                    request: picker.request,
                                    path,
                                    agent: None,
                                    fresh_tab: false,
                                })
                                .context("command queue is busy")
                            {
                                Ok(()) => picker.pending = true,
                                Err(failure) => error = Some(format!("{failure:#}")),
                            }
                        }
                        Ok(None) => {}
                        Err(failure) => error = Some(format!("{failure:#}")),
                    },
                }
            }
            Event::Input(crossterm::event::Event::Paste(text))
                if interaction_visible && error.is_none() =>
            {
                picker.paste(&text);
            }
            Event::Input(crossterm::event::Event::Resize(..)) => picker.pointer.invalidate(),
            Event::WindowColors(_) => {}
            Event::Input(crossterm::event::Event::FocusGained) => {
                *window_focused = true;
                #[cfg(target_os = "macos")]
                if crate::ghostty::is_outer_terminal() {
                    let _ = crate::ghostty::request_colors();
                }
            }
            Event::Input(crossterm::event::Event::FocusLost) => {
                *window_focused = false;
                picker.pointer.invalidate();
                redraw = false;
            }
            Event::Projects { request, projects } if picker.request == request => {
                picker.set_projects(projects);
            }
            Event::ProjectOpened {
                request, result, ..
            } if picker.request == request => match result {
                Ok(project) => return Ok(Some((project, false))),
                Err(failure) => {
                    picker.pending = false;
                    error = Some(failure);
                }
            },
            Event::Error(failure) => error = Some(failure),
            Event::Shutdown | Event::DrainOnShutdown => return Ok(None),
            _ => redraw = false,
        }
    }
}

/// Reopens the saved projects without ever failing as a whole: a folder, worktree, chat or
/// agent that cannot be reopened is left out and described in the returned lines, and a split
/// that loses a pane falls back to full width on the survivor. The first element is `None`
/// when no project could be reopened.
#[expect(clippy::too_many_arguments)]
fn restore_projects(
    snapshot: &restore::Snapshot,
    ownership: Option<&link::Requests>,
    settings: &Settings,
    socket: &Path,
    background_agents: bool,
    sandbox: Option<&Sandbox>,
    tx: &SyncSender<Event>,
    size: ratatui::layout::Size,
    next_session: &mut u64,
    link_ids: &mut LinkIds,
) -> (Option<(Project, Vec<Project>)>, Vec<String>) {
    // One read-only V2 session query covers saved OpenCode chats and the newest unclaimed
    // root chat in each folder whose pane remembers none; OMP chats are read per file.
    let mut opencode_ids = Vec::new();
    let mut opencode_folders = HashSet::new();
    let mut omp_panes = 0;
    for workspace in snapshot
        .projects
        .iter()
        .flat_map(|project| &project.workspaces)
    {
        for session in &workspace.sessions {
            if AgentKind::from_kind(&session.kind).is_some_and(|agent| !settings.allows(agent)) {
                continue;
            }
            match (session.kind.as_str(), session.resume.as_deref()) {
                ("omp", _) => omp_panes += 1,
                ("opencode", Some(identity)) => opencode_ids.push(identity),
                ("opencode", None) => {
                    // Older snapshots can name a symlink such as /tmp on macOS, while
                    // the CLI records the physical working directory it was launched in.
                    if opencode_folders.insert(workspace.path.clone())
                        && let Ok(physical) = workspace.path.canonicalize()
                    {
                        opencode_folders.insert(physical);
                    }
                }
                _ => {}
            }
        }
    }
    let opencode_folders = opencode_folders
        .iter()
        .filter_map(|path| path.to_str())
        .collect::<Vec<_>>();
    let mut opencode_chats = integration::opencode_chats(&opencode_ids, &opencode_folders)
        .map_err(|error| format!("{error:#}"));
    // Reopened panes inherit the window size, agent scheduling preference and scratch location.
    let mut omp_store = None;
    let area = ui::terminal_area(size, 0);
    let mut spawn = |kind: &str, resume: Option<integration::Resume<'_>>, cwd: &Path| {
        if kind == "omp" && omp_panes > 1 {
            // OMP checks its auth schema before altering it. Let one local, noninteractive
            // OMP finish any migration before the restored PTYs open the shared store.
            let ready = omp_store.get_or_insert_with(|| {
                crate::terminal::output_within(
                    std::process::Command::new("omp")
                        .args(["usage", "accounts", "--json", "--no-extensions"])
                        .current_dir(cwd),
                    "initialize OMP credential store",
                    Duration::from_secs(15),
                )
                .map(|_| ())
                .map_err(|error| format!("{error:#}"))
            });
            if let Err(error) = ready {
                anyhow::bail!("{error}");
            }
        }
        let id = *next_session;
        *next_session += 1;
        let body = ui::single_pane_body(area, kind);
        Session::spawn(
            id,
            kind,
            resume,
            cwd,
            socket,
            tx.clone(),
            body.height,
            body.width,
            None,
            background_agents,
            sandbox,
        )
    };
    let mut skipped = Vec::new();
    let mut projects = Vec::with_capacity(snapshot.projects.len());
    let mut current = None;
    for (index, saved) in snapshot.projects.iter().enumerate() {
        let Some(mut project) = restore_project(
            saved,
            ownership,
            settings,
            &mut opencode_chats,
            &mut spawn,
            &mut skipped,
            link_ids,
        ) else {
            continue;
        };
        project.order = projects.len() as u64;
        if index == snapshot.active_project {
            current = Some(projects.len());
        }
        projects.push(project);
    }
    if projects.is_empty() {
        return (None, skipped);
    }
    // If the current project itself was left out, the first one that reopened takes its place.
    let current = projects.remove(current.unwrap_or(0));
    (Some((current, projects)), skipped)
}

#[derive(Default)]
struct RestoreWorktrees {
    roots: HashMap<PathBuf, usize>,
    reused: bool,
}

/// Rediscover each saved folder, sharing the worktree list only when Git still names the
/// same common directory. The first surviving folder supplies the project's identity.
fn reopen_workspace<'a>(
    project: &'a mut Option<Project>,
    listing: &mut RestoreWorktrees,
    path: &Path,
    terminal_only: bool,
) -> Result<(&'a mut Project, Workspace)> {
    let path = folder(path)?;
    let repository = if terminal_only {
        None
    } else {
        worktree::discover_optional(&path)?
    };
    let Some(current) = project else {
        let mut opened = Project::from_folder(path, repository)?;
        let workspace = opened.workspaces.remove(0);
        return Ok((project.insert(opened), workspace));
    };
    match repository {
        Some(repository) if current.common_dir() == Some(repository.common_dir.as_path()) => {
            if listing.roots.is_empty() {
                listing.roots.extend(
                    current
                        .trees
                        .iter()
                        .enumerate()
                        .map(|(i, tree)| (tree.path.clone(), i)),
                );
            }
            if let Some(&index) = path
                .ancestors()
                .find_map(|parent| listing.roots.get(parent))
                && current.trees[index].path == repository.root
                && current.trees[index].is_checkout()
            {
                listing.reused = true;
                let workspace = Workspace::new(current.trees[index].clone());
                return Ok((current, workspace));
            }
            // A linked checkout may have appeared or disappeared under another checkout
            // while an earlier pane was starting. Resolve the path against a fresh list.
            let mut refreshed = Project::from_repository(path, repository)?;
            current.trees = refreshed.trees;
            listing.roots.clear();
            Ok((current, refreshed.workspaces.remove(0)))
        }
        other => {
            let mut opened = Project::from_folder(path, other)?;
            anyhow::ensure!(
                current.same_project(&opened),
                "no longer part of {}",
                current.name
            );
            Ok((current, opened.workspaces.remove(0)))
        }
    }
}

/// One saved project, or `None` when none of its folders reopened. Its panes are started with
/// `spawn`. Every item that cannot be reopened adds a line to `skipped`.
fn restore_project(
    saved: &restore::SavedProject,
    ownership: Option<&link::Requests>,
    settings: &Settings,
    opencode_chats: &mut Result<integration::OpencodeChats, String>,
    spawn: &mut impl FnMut(&str, Option<integration::Resume<'_>>, &Path) -> Result<Session>,
    skipped: &mut Vec<String>,
    link_ids: &mut LinkIds,
) -> Option<Project> {
    let mut project: Option<Project> = None;
    let mut listing = RestoreWorktrees::default();
    // Where each saved workspace, and each saved session of the active one, ended up.
    let mut workspaces: Vec<Option<usize>> = Vec::with_capacity(saved.workspaces.len());
    let mut active_sessions: Vec<Option<usize>> = Vec::new();
    for (index, saved_workspace) in saved.workspaces.iter().enumerate() {
        let path = &saved_workspace.path;
        let (project, mut workspace) =
            match reopen_workspace(&mut project, &mut listing, path, saved.terminal_only) {
                Ok(opened) => opened,
                Err(error) => {
                    skipped.push(format!("{}: {error:#}", path.display()));
                    workspaces.push(None);
                    continue;
                }
            };
        workspace.custom_name.clone_from(&saved_workspace.label);
        workspace.source = saved_workspace.source.clone();
        let mut sessions = Vec::with_capacity(saved_workspace.sessions.len());
        for saved_session in &saved_workspace.sessions {
            if let (Some(ownership), Some(job)) = (ownership, &saved_session.job) {
                match job.parse().and_then(|id| ownership.can_restore(&id)) {
                    Ok(true) => (),
                    Ok(false) => {
                        sessions.push(None);
                        continue;
                    }
                    Err(error) => {
                        skipped.push(format!("Could not verify ownership of {job}: {error:#}"));
                        sessions.push(None);
                        continue;
                    }
                }
            }
            if AgentKind::from_kind(&saved_session.kind)
                .is_some_and(|agent| !settings.allows(agent))
            {
                skipped.push(format!(
                    "{} session in {}: disabled in Crit settings",
                    saved_session.kind,
                    path.display()
                ));
                sessions.push(None);
                continue;
            }
            // An agent that remembers no chat picks up its folder's newest one.
            let folders = [path.to_str(), workspace.tree.path.to_str()]
                .into_iter()
                .flatten();
            let resume = match (saved_session.kind.as_str(), saved_session.resume.as_deref()) {
                (_, Some(identity)) => Some(integration::Resume::Chat(identity)),
                ("omp", None) => Some(integration::Resume::Continue),
                ("opencode", None) => opencode_chats
                    .as_ref()
                    .ok()
                    .and_then(|chats| folders.clone().find_map(|folder| chats.latest.get(folder)))
                    .map(|chat| integration::Resume::Chat(chat.as_str())),
                _ => None,
            };
            let launch_cwd = saved_session.cwd.as_deref().unwrap_or(&workspace.tree.path);
            let spawned = check_resume(saved_session, opencode_chats).and_then(|()| {
                // Native TUIs assign an ID before the first turn is on disk. A pane that
                // closed empty gets a new chat, without ever choosing a sibling's history.
                let resume = match (saved_session.kind.as_str(), resume) {
                    ("codex", Some(integration::Resume::Chat(id)))
                        if matches!(crate::codex_chat::exists(launch_cwd, id), Ok(false)) =>
                    {
                        None
                    }
                    ("gemini", Some(integration::Resume::Chat(id)))
                        if !crate::gemini_chat::exists(launch_cwd, id)? =>
                    {
                        None
                    }
                    _ => resume,
                };
                spawn(&saved_session.kind, resume, launch_cwd)
            });
            match spawned {
                Ok(mut session) => {
                    session.label.clone_from(&saved_session.label);
                    if let Some(job) = &saved_session.job {
                        link_ids.insert(
                            session.id,
                            PaneJob {
                                id: Some(job.parse().expect("validated snapshot job")),
                                ..PaneJob::default()
                            },
                        );
                    }
                    if saved_session.kind == "opencode"
                        && saved_session.resume.is_none()
                        && let Ok(chats) = opencode_chats.as_mut()
                    {
                        for folder in folders {
                            chats.latest.remove(folder);
                        }
                    }
                    sessions.push(Some(workspace.sessions.len()));
                    workspace.sessions.push(session);
                }
                Err(error) => {
                    skipped.push(format!(
                        "{} session in {}: {error:#}",
                        saved_session.kind,
                        path.display()
                    ));
                    sessions.push(None);
                }
            }
        }
        let primary = sessions.get(saved_workspace.selected).copied().flatten();
        // If a shared split loses its primary session, select its surviving peer.
        let peer = saved
            .secondary_session
            .filter(|_| index == saved.active)
            .and_then(|peer| sessions.get(peer).copied().flatten());
        workspace.selected = primary.or(peer).unwrap_or(0);
        workspace.terminal_splits = saved_workspace
            .terminal_splits
            .iter()
            .filter_map(|split| {
                let primary = sessions.get(split.primary).copied().flatten()?;
                let secondary = sessions.get(split.secondary).copied().flatten()?;
                Some(TerminalSplit {
                    primary: workspace.sessions[primary].id,
                    secondary: workspace.sessions[secondary].id,
                    layout: match split.layout {
                        restore::SavedLayout::Full => return None,
                        restore::SavedLayout::Vertical => LayoutMode::Vertical,
                        restore::SavedLayout::Horizontal => LayoutMode::Horizontal,
                    },
                    split_ratio: split.split_ratio,
                    height_ratio: split.height_ratio,
                })
            })
            .collect();
        workspaces.push(Some(project.workspaces.len()));
        project.workspaces.push(workspace);
        if index == saved.active {
            active_sessions = sessions;
        }
    }
    let mut project = project?;
    // Earlier panes can change another checkout's branch, HEAD or lock while starting.
    // Refresh what will be displayed while keeping each running pane at its launch path.
    if listing.reused
        && let Some(repository) = &project.repository
        && let Ok(trees) = worktree::list(repository)
    {
        project.refresh_workspaces(&trees, false);
        project.trees = trees;
    }
    project.tiled = saved.tiled;
    if let Some(name) = &saved.label {
        project.name.clone_from(name);
        project.custom_name = true;
    }
    let active = workspaces.get(saved.active).copied().flatten();
    let secondary = saved
        .secondary
        .map(|index| workspaces.get(index).copied().flatten());
    let secondary_session = saved
        .secondary_session
        .map(|index| active_sessions.get(index).copied().flatten());
    // The split survives only if both panes do; otherwise it is full width on what is left,
    // which keeps every invariant `Snapshot::validate` checks.
    if let Some(active) = active
        && let Some(Some(secondary)) = secondary
        && secondary_session.is_none_or(|session| {
            session.is_some_and(|session| session != project.workspaces[active].selected)
        })
    {
        project.active = active;
        project.secondary = Some(secondary);
        project.secondary_session = secondary_session.flatten();
        project.focus_secondary = saved.focus_secondary;
        project.layout = match saved.layout {
            restore::SavedLayout::Full => LayoutMode::Full,
            restore::SavedLayout::Vertical => LayoutMode::Vertical,
            restore::SavedLayout::Horizontal => LayoutMode::Horizontal,
        };
    } else {
        project.active = active.or(secondary.flatten()).unwrap_or(0);
    }
    project.split_ratio = saved.split_ratio;
    project.height_ratio = saved.height_ratio;
    project.grid_sizes.clone_from(&saved.grid_sizes);
    // Older snapshots contain only the visible shared split.
    project.remember_terminal_split();
    Some(project)
}

/// Why a saved chat cannot be resumed. OMP chats are read here; every OpenCode chat was looked
/// up at once in `opencode`.
fn check_resume(
    session: &restore::SavedSession,
    opencode: &Result<integration::OpencodeChats, String>,
) -> Result<()> {
    let Some(identity) = session.resume.as_deref() else {
        return Ok(());
    };
    integration::validate_resume(&session.kind, identity)?;
    if session.kind == "opencode" {
        match opencode {
            Ok(chats) => anyhow::ensure!(
                chats.existing.contains(identity),
                "saved OpenCode chat does not exist: {identity}"
            ),
            Err(error) => anyhow::bail!("{error}"),
        }
    }
    Ok(())
}

/// Frames that come within this long of the one before count as streaming: see `frame_interval`.
const STREAMING_GAP: Duration = Duration::from_millis(100);

/// Typing and short navigation transitions get a 16 ms frame budget in the focused window.
/// Continuous pane output runs at 33 ms once typing has been quiet for `STREAMING_GAP`.
/// Background output uses 100 ms frames, with a brief allowance for the tab selection reveal.
fn frame_interval(
    window_focused: bool,
    streaming: bool,
    since_typed: Duration,
    navigation_animating: bool,
) -> Duration {
    if !window_focused && !navigation_animating {
        Duration::from_millis(100)
    } else if streaming && since_typed >= STREAMING_GAP && !navigation_animating {
        Duration::from_millis(33)
    } else {
        Duration::from_millis(16)
    }
}

fn start_terminal_input(
    tx: SyncSender<Event>,
    outer_keys: OuterKeys,
) -> Result<(TerminalGuard, signal_hook::iterator::Handle)> {
    #[cfg(target_os = "macos")]
    let signal_handle = shutdown::watch(libc::STDIN_FILENO, tx.clone())?;
    #[cfg(not(target_os = "macos"))]
    let signal_handle = {
        let signal_tx = tx.clone();
        let mut signals =
            signal_hook::iterator::Signals::new([libc::SIGTERM, libc::SIGHUP, libc::SIGINT])?;
        let signal_handle = signals.handle();
        std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                if let Some(signal) = signals.forever().next() {
                    let _ = signal_tx.send(Event::from_shutdown_signal(signal));
                }
            })?;
        signal_handle
    };
    let guard = TerminalGuard::enter(outer_keys.clone())?;
    install_panic_hook(outer_keys);
    #[cfg(target_os = "macos")]
    let mut colors = crate::ghostty::is_outer_terminal().then(crate::ghostty::ColorInput::default);
    #[cfg(target_os = "macos")]
    if colors.is_some() {
        crate::ghostty::request_colors()?;
    }
    std::thread::Builder::new()
        .name("input".into())
        .spawn(move || {
            loop {
                #[cfg(target_os = "macos")]
                let input = if let Some(colors) = &mut colors {
                    colors.read()
                } else {
                    crossterm::event::read().map(Event::Input)
                };
                #[cfg(not(target_os = "macos"))]
                let input = crossterm::event::read().map(Event::Input);
                match input {
                    Ok(event) => {
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        if !terminal_closed() {
                            let _ = tx.send(Event::Error(format!("terminal input: {error}")));
                        }
                        let _ = tx.send(Event::Shutdown);
                        break;
                    }
                }
            }
        })?;
    Ok((guard, signal_handle))
}

pub fn run_settings() -> Result<()> {
    anyhow::ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "crit settings needs an interactive terminal"
    );
    let path = Settings::path()?;
    let mut dialog = SettingsDialog::new(Settings::read_from(&path)?, path);
    let (tx, rx) = mpsc::sync_channel(32);
    let (guard, signals) = start_terminal_input(tx, OuterKeys::None)?;
    let output = FrameWriter::default();
    let mut terminal = Terminal::new(CrosstermBackend::new(output.clone()))?;
    let mut redraw = true;
    let mut dialogs = crate::dialog_size::DialogSizes::default();
    let saved = loop {
        if redraw {
            dialogs.begin(crate::dialog_size::Layer::Standalone);
            if !draw_current_frame(&mut terminal, &output, |frame| {
                ui::draw_settings(frame, &dialogs, &dialog)
            })? {
                break false;
            }
        }
        redraw = true;
        let event = rx.recv()?;
        if let Event::Input(input) = &event
            && let Some(changed) = dialogs.input(crate::dialog_size::Layer::Standalone, input)
        {
            redraw = changed;
            continue;
        }
        let event = match event {
            Event::Input(crossterm::event::Event::Mouse(mouse)) => {
                let Some(key) = dialog.mouse_key(mouse) else {
                    redraw = false;
                    continue;
                };
                Event::Input(crossterm::event::Event::Key(KeyEvent::new(
                    key,
                    KeyModifiers::NONE,
                )))
            }
            event => event,
        };
        match event {
            Event::Input(crossterm::event::Event::Key(key))
                if key.kind != KeyEventKind::Release =>
            {
                if key.code == KeyCode::Esc
                    || (key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c' | 'C')))
                {
                    break false;
                }
                let size = terminal.size()?;
                if size.width >= 30 && size.height >= 10 && dialog.key(key) {
                    break true;
                }
            }
            Event::Input(crossterm::event::Event::Resize(..)) => dialog.pointer.invalidate(),
            Event::Input(crossterm::event::Event::FocusLost) => {
                dialog.pointer.invalidate();
                redraw = false;
            }
            Event::Input(crossterm::event::Event::FocusGained) =>
            {
                #[cfg(target_os = "macos")]
                if crate::ghostty::is_outer_terminal() {
                    let _ = crate::ghostty::request_colors();
                }
            }
            Event::WindowColors(_) => {}
            Event::Error(message) => anyhow::bail!("{message}"),
            Event::Shutdown | Event::DrainOnShutdown => break false,
            _ => redraw = false,
        }
    };
    signals.close();
    drop(guard);
    if saved {
        println!("Saved Crit settings to {}", dialog.path.display());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RestoreMode {
    Default,
    Resume,
    Fresh,
}

pub fn run(
    path: &Path,
    agent: Option<AgentKind>,
    outer_keys: OuterKeys,
    direct_start: bool,
    restore_mode: RestoreMode,
    prefer_background: bool,
    settings: Settings,
) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        anyhow::bail!("Crit needs an interactive terminal; use --help for noninteractive commands");
    }
    let mut desktop = crate::desktop_frame::Publisher::take();
    // Startup failures remain actionable, but routine status never interrupts the terminal.
    let mut warnings: Vec<String> = Vec::new();
    let sandbox = Sandbox::open(&mut warnings);
    if let Some(sandbox) = &sandbox {
        for name in ["TMPDIR", "TMP", "TEMP"] {
            // SAFETY: no other thread exists yet, as `start_worker` below starts the first, so
            // nothing reads the environment while it changes. Every helper Crit runs (the
            // updaters, Ask Crit's `omp --print`, Git, Docker) then keeps its temp files in the
            // sandbox too.
            unsafe { std::env::set_var(name, sandbox.root()) };
        }
    }
    let (tx, rx) = mpsc::sync_channel(128);
    if let Some(publisher) = &desktop {
        publisher.start_input(tx.clone())?;
    }
    let jobs = start_worker(tx.clone(), sandbox.clone())?;
    let (_guard, signal_handle) = start_terminal_input(tx.clone(), outer_keys.clone())?;
    let output = FrameWriter::default();
    // Fixed, as `draw_frame` fits it to the size read for each frame.
    let mut terminal = Terminal::with_options(
        CrosstermBackend::new(output.clone()),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(window_size()?.into()),
        },
    )?;
    let fresh = restore_mode == RestoreMode::Fresh;
    let mut store = match restore::Store::open_for_window() {
        Ok(None) if restore_mode == RestoreMode::Resume => {
            anyhow::bail!("the saved workspace is already open in another Crit window");
        }
        Ok(store) => store,
        Err(error) => {
            warnings.push(format!(
                "Workspace restoration/saving unavailable: {error:#}. This window will not replace the saved workspace."
            ));
            None
        }
    };
    // Updates must finish before restoration or direct launch opens an agent executable.
    let mut window_focused = true;
    if !finish_startup_updates(
        &mut terminal,
        &output,
        &rx,
        updates::start(store.is_some(), &settings),
        &mut warnings,
        &mut window_focused,
    )? {
        signal_handle.close();
        return Ok(());
    }
    let snapshot = if fresh {
        None
    } else {
        match store.as_ref().map(restore::Store::load).transpose() {
            Ok(snapshot) => snapshot.flatten(),
            Err(error) => {
                warnings.push(format!(
                    "Saved workspace could not be loaded: {error:#}. Original state retained; saving disabled. Use --fresh to replace it."
                ));
                store = None;
                None
            }
        }
    };
    let background_agents = prefer_background
        || snapshot
            .as_ref()
            .is_none_or(|saved| saved.background_agents);
    let mut native_keys = snapshot.as_ref().is_some_and(|saved| saved.native_keys);
    if let Err(error) = outer_keys.set_native(native_keys, &tx) {
        warnings.push(format!("{error:#}"));
    }
    let server = integration::start(tx.clone())?;
    let mut next_session = 1;
    let mut link_ids = LinkIds::new();
    let settings_path = Settings::path()?;
    let link_state = restore::state_directory();
    let ownership = link_state
        .as_ref()
        .ok()
        .map(|state| link::Requests::new(settings_path.parent().unwrap(), state));
    anyhow::ensure!(
        snapshot.is_none() || ownership.is_some(),
        "Cannot check saved job ownership without the workspace state directory"
    );
    let (restored, skipped) = match &snapshot {
        Some(snapshot) => restore_projects(
            snapshot,
            ownership.as_ref(),
            &settings,
            &server.socket_path,
            background_agents,
            sandbox.as_ref(),
            &tx,
            terminal.size()?,
            &mut next_session,
            &mut link_ids,
        ),
        None => (None, Vec::new()),
    };
    if !skipped.is_empty() {
        // Keep the file as it was before the first checkpoint replaces it. A snapshot only
        // loads through a store, so both exist here.
        let kept = match (&store, &snapshot) {
            (Some(store), Some(snapshot)) => store.back_up(snapshot),
            _ => Err(anyhow::anyhow!("no saved workspace is open")),
        };
        let items = format!(
            "{} item{}",
            skipped.len(),
            if skipped.len() == 1 { "" } else { "s" }
        );
        let summary = match kept {
            Ok(backup) if restored.is_some() => format!(
                "Reopened the saved workspace without the {items} above. The previous workspace file is kept at {}.",
                backup.display()
            ),
            Ok(backup) => format!(
                "None of the saved projects could be reopened. The previous workspace file is kept at {}.",
                backup.display()
            ),
            Err(error) => {
                store = None;
                format!(
                    "The items above could not be reopened, and the previous workspace file could not be kept ({error:#}); saving is disabled for this window."
                )
            }
        };
        warnings.push(format!("{}\n{summary}", skipped.join("\n")));
    }
    let was_restored = restored.is_some();
    let (project, saved_projects, start_shell) = if let Some((project, saved)) = restored {
        (project, saved, false)
    } else {
        let selection = match direct_start.then(|| Project::open(path)) {
            Some(Ok(project)) => Ok(Some((project, false))),
            result => {
                warnings.extend(
                    result
                        .and_then(Result::err)
                        .map(|error| format!("{error:#}")),
                );
                let shown = warnings.join("\n");
                let selected = choose_project(
                    &mut terminal,
                    &output,
                    &rx,
                    &tx,
                    &jobs,
                    path,
                    &settings,
                    (!shown.is_empty()).then_some(shown.as_str()),
                    store.is_none(),
                    &outer_keys,
                    &mut native_keys,
                    &mut window_focused,
                );
                warnings.clear();
                selected
            }
        };
        match selection {
            Ok(Some((project, start_shell))) => (project, Vec::new(), start_shell),
            result => {
                signal_handle.close();
                return result.map(|_| ());
            }
        }
    };
    #[cfg(target_os = "linux")]
    let check_watcher = match checks::watch(tx.clone()) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            warnings.push(format!("Check status notifications unavailable: {error:#}. Use Check environment status to refresh."));
            None
        }
    };
    let active = project.active;
    let link = Some(WindowLink::open(
        settings_path.parent().unwrap(),
        link_state.ok(),
        store.is_some(),
        &tx,
        &mut warnings,
    ));
    let mut app = App {
        split_dividers: Vec::new(),
        split_drag: None,
        project,
        saved_projects,
        checks: Vec::new(),
        unsaved_window: store.is_none(),
        native_keys,
        overview_sidebar: snapshot
            .as_ref()
            .is_some_and(|saved| saved.overview_sidebar),
        overview_sizes: snapshot
            .as_ref()
            .map(|s| s.overview_sizes)
            .unwrap_or_default(),
        remote_jobs: Vec::new(),
        link,
        link_ids,
        link_requests: HashMap::new(),
        link_transfers: HashMap::new(),
        link_opens: HashMap::new(),
        resource_width: snapshot.as_ref().and_then(|s| s.resource_width),
        background_agents,
        modal: None,
        alert: None,
        panes: Vec::with_capacity(2),
        next_panes: Vec::with_capacity(2),
        visible_sessions: Vec::new(),
        scroll_drag: None,
        mouse_capture: None,
        selection: None,
        tab_hits: Vec::new(),
        chat_strip: ChatStrip::default(),
        tab_views: Vec::new(),
        tab_motion: Default::default(),
        window_colors: None,
        colors_pending: false,
        chrome_hits: Vec::new(),
        zoomed: false,
        worktree_pane: None,
        worktree_hits: Vec::new(),
        worktree_area: None,
        resources_drag: false,
        dialogs: Default::default(),
        interaction_visible: true,
        window_focused,
        should_quit: false,
        settings,
        settings_path,
        tool_dialog: None,
        agent_override: agent,
        next_session,
        next_request: 1,
        pending_creations: VecDeque::new(),
        pending_removals: HashMap::new(),
        service_jobs: HashSet::new(),
        state_dirty: true,
        last_saved: None,
        metadata_pending: false,
        metadata_checked: Instant::now() - App::METADATA_INTERVAL,
        socket: server.socket_path.clone(),
        tx: tx.clone(),
        jobs,
        clipboard: Default::default(),
        outer_keys,
        sandbox,
        sandbox_cleaning: false,
        sandbox_due: Instant::now(),
    };
    if !was_restored {
        let launched = if start_shell {
            app.spawn(active, "shell", None)
        } else {
            app.ensure_session(active)
        };
        if let Err(error) = launched {
            warnings.push(format!(
                "{error:#}. F1 → ask to start another agent or shell."
            ));
        }
    }
    // An explicit --repo/--agent also opens after a restore, as one more tab.
    if was_restored
        && direct_start
        && let Err(error) =
            Project::open(path).and_then(|project| app.open_project(project, None, true))
    {
        warnings.push(format!("Could not open {}: {error:#}", path.display()));
    }
    if !warnings.is_empty() {
        app.show_alert("Startup", warnings.join("\n"));
    }
    app.request_window_colors();
    // The longest a frame stays held while panes keep repainting: a window drag resizes
    // them with every pointer move, and an app can stream output after a resize. Either
    // would otherwise freeze the screen until the resize is forgotten.
    let max_hold = Duration::from_millis(120);
    // As if the last frame and keystroke were a quiet spell ago.
    let mut last_draw = Instant::now() - STREAMING_GAP;
    let mut last_typed = last_draw;
    // Whether the last frame came within `STREAMING_GAP` of the one before it.
    let mut streaming = false;
    let mut held_since: Option<Instant> = None;
    let mut redraw = true;
    // Time from the last draw to the next animation frame. A settled interface has no tick.
    let mut tick: Option<Duration> = None;
    // A closing terminal may fail the next ioctl or frame write before its shutdown event
    // reaches the UI. Take the same final checkpoint on either path.
    let ui_result = loop {
        if app.should_quit {
            break Ok(());
        }
        app.refresh_metadata();
        app.clean_sandbox();
        redraw |= app.maintain_link();
        if app.should_quit {
            break Ok(());
        }
        if tick.is_some_and(|tick| last_draw.elapsed() >= tick) {
            redraw = true;
        }
        let mut retry_at = None;
        if redraw
            && last_draw.elapsed()
                >= frame_interval(
                    app.window_focused,
                    streaming,
                    last_typed.elapsed(),
                    tick.is_some() && app.navigation_animating(),
                )
        {
            // Sized before the hold is checked: the resize is what makes an app repaint, and
            // a frame drawn before that would show the pane's old content cut to its new size.
            let size = match window_size() {
                Ok(size) => size,
                Err(_) if terminal_closed() => break Ok(()),
                Err(error) => break Err(error.into()),
            };
            let panes_already_drawn = match ui::resize_sessions(&mut app, size) {
                Ok(drawn) => drawn,
                Err(error) => break Err(error),
            };
            let now = Instant::now();
            let deadline = held_since.unwrap_or(now) + max_hold;
            let hold = if deadline <= now {
                Duration::ZERO
            } else {
                app.frame_hold(panes_already_drawn && app.tab_motion.revealing())
            };
            if hold.is_zero() {
                if let Err(error) = draw_frame(&mut terminal, &output, size, |frame| {
                    tick = if desktop.is_some() {
                        ui::draw_window(frame, &mut app, true)
                    } else {
                        ui::draw(frame, &mut app)
                    };
                    if let Some(desktop) = &mut desktop
                        && !desktop.draw(&app)
                    {
                        let retry = Duration::from_millis(32);
                        tick = Some(tick.map_or(retry, |delay| delay.min(retry)));
                    }
                }) {
                    if terminal_closed() {
                        break Ok(());
                    }
                    break Err(error);
                }
                redraw = false;
                let now = Instant::now();
                streaming = now.duration_since(last_draw) < STREAMING_GAP;
                last_draw = now;
                held_since = None;
            } else {
                held_since.get_or_insert(now);
                retry_at = Some((now + hold).min(deadline));
            }
        }
        redraw |= app.checkpoint(&mut store);
        app.settle_handoffs(store.is_some());
        app.advance_shutdown_handoff();
        let deadline = if let Some(retry) = retry_at {
            // The reader wakes us early when a synchronized update ends or a resized pane
            // first repaints. A silent pane needs only its deadline.
            Some(retry)
        } else if redraw {
            Some(
                last_draw
                    + frame_interval(
                        app.window_focused,
                        streaming,
                        last_typed.elapsed(),
                        tick.is_some() && app.navigation_animating(),
                    ),
            )
        } else {
            tick.map(|tick| last_draw + tick)
                .into_iter()
                .chain(app.maintenance_deadline())
                .min()
        };
        let received = match deadline {
            Some(deadline) => rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        let event = match received {
            Ok(event) => Some(event),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(_) => break Ok(()),
        };
        if let Some(event) = event {
            let mut handle = |event: Event| {
                if matches!(
                    event,
                    Event::Input(
                        crossterm::event::Event::Key(_) | crossterm::event::Event::Paste(_)
                    )
                ) {
                    last_typed = Instant::now();
                }
                match app.handle(event) {
                    Ok(changed) => redraw |= changed,
                    Err(error) => {
                        app.show_error(format!("{error:#}"));
                        redraw = true;
                    }
                }
            };
            handle(event);
            for _ in 0..127 {
                let Ok(event) = rx.try_recv() else {
                    break;
                };
                handle(event);
            }
        }
    };
    let linked = app.finish_link().context("updating linked jobs at exit");
    let saved = app.checkpoint_on_exit(store.as_ref(), &rx);
    if let Some(view) = app.link.as_mut().and_then(|link| link.closing_view.take()) {
        view.wait_for_departure(Duration::from_secs(5));
    }
    signal_handle.close();
    drop(app);
    drop(store);
    #[cfg(target_os = "linux")]
    drop(check_watcher);
    #[cfg(target_os = "linux")]
    checks::close_window(std::process::id()).context("checking runtime cleanup is blocked")?;
    drop(server);
    saved.and(linked).and(ui_result)
}

#[cfg(test)]
pub(crate) fn strip_test_app() -> App {
    tests::interaction_app().0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_publication_maps_every_pane_state() {
        use link::JobState::*;
        for (name, agent, reported_shell) in [
            ("working", Some(Running), Some(Running)),
            ("running", Some(Running), Some(Running)),
            ("starting", Some(Running), Some(Running)),
            ("input", Some(Waiting), Some(Waiting)),
            ("blocked", Some(Waiting), Some(Waiting)),
            ("error", Some(Waiting), Some(Waiting)),
            ("idle", Some(Idle), Some(Idle)),
            ("done", Some(Idle), Some(Idle)),
            ("unknown", Some(Idle), None),
            ("exited", None, None),
        ] {
            assert_eq!(published_state(true, false, name), agent, "{name}");
            assert_eq!(published_state(false, true, name), reported_shell, "{name}");
            assert_eq!(published_state(false, false, name), None, "{name}");
        }
    }

    #[test]
    fn local_inventory_keeps_real_agents_but_not_viewers_without_link_storage() {
        let (mut app, _, _events) = interaction_app();
        let temp = tempfile::tempdir().unwrap();
        app.link = Some(WindowLink::open(
            temp.path(),
            None,
            false,
            &app.tx,
            &mut Vec::new(),
        ));
        for (id, kind) in [(1, "claude"), (2, "remote")] {
            app.project.workspaces[0].sessions.push(
                Session::spawn(
                    id,
                    kind,
                    None,
                    temp.path(),
                    &app.socket,
                    app.tx.clone(),
                    10,
                    40,
                    Some(("/bin/cat".into(), Vec::new())),
                    false,
                    None,
                )
                .unwrap(),
            );
        }
        assert!(app.maintain_link());
        let [job] = app.local_link_jobs() else {
            panic!("expected only the hosted agent")
        };
        assert_eq!(app.local_job_session(&job.id), Some(1));
        assert!(job.description.as_deref().unwrap().contains("claude"));
    }

    #[test]
    fn an_unlinked_shell_sleeps_until_a_new_job_needs_publishing() {
        let (mut app, _jobs, _events) = interaction_app();
        let dir = tempfile::tempdir().unwrap();
        app.project.repository = None;
        app.link = Some(WindowLink::open(
            dir.path(),
            None,
            false,
            &app.tx,
            &mut Vec::new(),
        ));
        let shell = sleeping_session(&app, dir.path(), 1);
        app.project.workspaces[0].sessions.push(shell);
        assert!(!app.publish_link_jobs().unwrap());
        assert_eq!(app.maintenance_deadline(), None);

        let mut agent = sleeping_session(&app, dir.path(), 2);
        agent.kind = "opencode".into();
        app.project.workspaces[0].sessions.push(agent);
        let deadline = Instant::now() + WindowLink::PUBLISH_INTERVAL;
        app.link.as_mut().unwrap().next_publish = deadline;
        assert!(!app.publish_link_jobs().unwrap());
        assert_eq!(app.maintenance_deadline(), Some(deadline));
        app.link.as_mut().unwrap().next_publish = Instant::now();
        assert!(app.publish_link_jobs().unwrap());
        assert_eq!(app.local_link_jobs().len(), 1);

        app.project.workspaces[0].sessions.pop();
        app.link.as_mut().unwrap().next_publish = Instant::now();
        assert!(app.publish_link_jobs().unwrap());
        assert_eq!(app.maintenance_deadline(), None);
    }

    #[test]
    fn publication_classifies_other_clones_of_a_work_project_including_restored_external_agents() {
        let (mut app, _, _events) = interaction_app();
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let marked = directory.join("marked");
        let clone = directory.join("another-clone");
        let git = |at: &Path, args: &[&str]| {
            let output = worktree::git(at).args(args).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&directory, &["init", "-q", "marked"]);
        git(
            &marked,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "commit.gpgSign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "first",
            ],
        );
        git(&directory, &["clone", "-q", "marked", "another-clone"]);
        let shallow = directory.join("shallow");
        git(
            &directory,
            &[
                "clone",
                "-q",
                "--depth=1",
                &format!("file://{}", marked.display()),
                "shallow",
            ],
        );
        let key = link::checkout_key(&marked).unwrap().unwrap().to_string();
        let config = serde_json::json!({"device": "0".repeat(32), "work": false, "peers": [], "work_projects": [{"key": key, "path": marked}]});
        std::fs::write(directory.join("link.json"), config.to_string()).unwrap();
        let mut runtime = link::Runtime::start(&directory, &directory.join("state"), true, || {})
            .unwrap()
            .unwrap();
        let external_cwd = clone.join("component");
        std::fs::create_dir(&external_cwd).unwrap();
        let mut restored = Project::terminal(&directory).unwrap();
        let mut cloned = Project::open(&clone).unwrap();
        let mut incomplete = Project::open(&shallow).unwrap();
        let session = |id, cwd: &Path| {
            Session::spawn(
                id,
                "claude",
                None,
                cwd,
                &app.socket,
                app.tx.clone(),
                10,
                40,
                Some(("/bin/cat".into(), Vec::new())),
                false,
                None,
            )
            .unwrap()
        };
        cloned.workspaces[0].sessions.push(session(1, &clone));
        incomplete.workspaces[0].sessions.push(session(4, &shallow));
        restored.workspaces[0]
            .sessions
            .push(session(2, &external_cwd));
        restored.workspaces[0].sessions.push(session(3, &directory));
        let mut jobs = Vec::new();
        let checkouts = runtime.work_checkouts().unwrap();
        collect_link_jobs(&cloned, &mut app.link_ids, false, checkouts, &mut jobs).unwrap();
        collect_link_jobs(&incomplete, &mut app.link_ids, false, checkouts, &mut jobs).unwrap();
        collect_link_jobs(&restored, &mut app.link_ids, false, checkouts, &mut jobs).unwrap();
        assert_eq!(
            jobs.iter().map(|job| job.work).collect::<Vec<_>>(),
            [true, true, false]
        );
        assert_eq!(app.link_ids[&2].external_checkout.as_ref(), Some(&clone));
        git(&shallow, &["fetch", "-q", "--unshallow"]);
        jobs.clear();
        collect_link_jobs(&incomplete, &mut app.link_ids, false, checkouts, &mut jobs).unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].work);
    }

    #[test]
    fn link_publication_keeps_shell_identity_across_reports_and_omits_exits() {
        let (mut app, _, _events) = interaction_app();
        let temp = tempfile::tempdir().unwrap();
        app.project.workspaces[0].sessions.push(
            Session::spawn(
                1,
                "shell",
                None,
                temp.path(),
                &app.socket,
                app.tx.clone(),
                10,
                40,
                Some(("/bin/cat".into(), Vec::new())),
                false,
                None,
            )
            .unwrap(),
        );
        let mut jobs = Vec::new();
        collect_link_jobs(
            &app.project,
            &mut app.link_ids,
            true,
            &mut Default::default(),
            &mut jobs,
        )
        .unwrap();
        assert!(jobs.is_empty());

        let report = |state| crate::program_status::Summary {
            id: "compile".into(),
            state,
            detail: crate::program_status::Detail {
                app: Some("cargo".into()),
                ..Default::default()
            },
        };
        app.project.workspaces[0].sessions[0].program_status =
            Some(report(crate::program_status::State::Working));
        collect_link_jobs(
            &app.project,
            &mut app.link_ids,
            true,
            &mut Default::default(),
            &mut jobs,
        )
        .unwrap();
        let [job] = jobs.as_slice() else {
            panic!("expected one reported shell")
        };
        assert_eq!((job.state, job.work), (link::JobState::Running, true));
        let id = job.id.clone();
        jobs.clear();

        app.project.workspaces[0].sessions[0].program_status = None;
        collect_link_jobs(
            &app.project,
            &mut app.link_ids,
            true,
            &mut Default::default(),
            &mut jobs,
        )
        .unwrap();
        assert!(jobs.is_empty());

        let pane = &mut app.project.workspaces[0].sessions[0];
        pane.program_status = Some(report(crate::program_status::State::Idle));
        pane.label = Some("CI checks".into());
        collect_link_jobs(
            &app.project,
            &mut app.link_ids,
            false,
            &mut Default::default(),
            &mut jobs,
        )
        .unwrap();
        assert!(jobs[0].work, "a running job keeps its work classification");
        assert_eq!(jobs[0].id, id);
        assert_eq!(jobs[0].description.as_deref(), Some("CI checks"));
        jobs.clear();

        app.project.workspaces[0].sessions[0].state = AgentState::Exited;
        collect_link_jobs(
            &app.project,
            &mut app.link_ids,
            true,
            &mut Default::default(),
            &mut jobs,
        )
        .unwrap();
        assert!(jobs.is_empty());
    }

    #[test]
    fn link_descriptions_use_the_pane_label_or_program_and_folder_labels() {
        assert_eq!(
            job_description(Some("Build"), "claude", "Crit", "mac"),
            "Build"
        );
        assert_eq!(
            job_description(None, "claude", "Crit", "Crit"),
            "claude · Crit"
        );
        assert_eq!(
            job_description(None, "claude", "Crit", "mac"),
            "claude · Crit / mac"
        );
        assert_eq!(
            job_description(
                Some(&format!("\u{1b}{}", "界".repeat(100))),
                "claude",
                "",
                ""
            ),
            "界".repeat(96),
        );
    }

    #[test]
    fn compact_new_tab_keeps_the_branch_input_and_validation_message_visible() {
        use ratatui::{Terminal, backend::TestBackend};

        let (mut app, _jobs, _events) = interaction_app();
        app.action(Action::NewTab).unwrap();
        let Some(Modal::NewTab(picker)) = &mut app.modal else {
            unreachable!()
        };
        picker.programs = vec![AgentKind::Claude, AgentKind::Shell];
        picker.program = 0;
        picker.step = NewTabStep::Branch {
            input: "topic/界".into(),
            request: 1,
        };
        picker.error = Some("Git rejected the branch because a reference already exists".into());

        let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..10)
            .map(|y| (0..30).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        assert!(
            rows.iter()
                .any(|row| row.contains("New tab") && row.contains("Claude Code")),
            "{}",
            rows.join("\n")
        );
        assert!(rows.iter().any(|row| row.contains("topic/界")));
        assert!(
            rows.iter()
                .any(|row| row.contains("Git rej") && row.contains("exists"))
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("Enter") && row.contains("Esc"))
        );
    }

    #[test]
    fn new_tab_click_opens_the_displayed_folder_and_ignores_unpaired_releases() {
        let (mut app, jobs, _events) = interaction_app();
        app.action(Action::NewTab).unwrap();
        let location = Rect::new(12, 8, 20, 1);
        let register = |app: &App, index| {
            let Some(Modal::NewTab(picker)) = &app.modal else {
                panic!("expected the new-tab launcher")
            };
            picker.pointer.begin();
            picker.pointer.add(location, NewTabHit::Row(index));
        };
        let down = || mouse_event(MouseEventKind::Down(MouseButton::Left), 14, 8);
        let up = || mouse_event(MouseEventKind::Up(MouseButton::Left), 14, 8);
        register(&app, 1);
        app.handle(up()).unwrap();
        app.handle(down()).unwrap();
        app.handle(focus_event(false)).unwrap();
        register(&app, 1);
        app.handle(up()).unwrap();
        assert!(jobs.try_recv().is_err());
        app.handle(down()).unwrap();
        app.handle(up()).unwrap();
        let Job::Projects { request, .. } = jobs.try_recv().unwrap() else {
            panic!("expected folder discovery")
        };
        let path = PathBuf::from("/example/project");
        app.handle(Event::Projects {
            request,
            projects: vec![path.clone()],
        })
        .unwrap();
        app.handle(Event::Input(crossterm::event::Event::Paste("/exa".into())))
            .unwrap();
        register(&app, 0);
        app.handle(down()).unwrap();
        app.handle(up()).unwrap();
        assert!(
            matches!(jobs.try_recv().unwrap(), Job::OpenProject { path: picked, .. } if picked == path)
        );
    }

    #[test]
    fn swap_and_balance_keep_focus_and_attention_finds_the_pending_pane() {
        let (mut app, _jobs, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        app.project.workspaces[0].sessions = (1..=3)
            .map(|id| sleeping_session(&app, directory.path(), id))
            .collect();
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(1);
        app.project.layout = LayoutMode::Vertical;
        app.project.focus_secondary = true;
        app.project.split_ratio = 6200;
        app.run_command(IntentCommand::SwapPanes).unwrap();
        assert_eq!(app.focused_session().unwrap().id, 2);
        assert!(!app.project.focus_secondary);
        assert_eq!(app.project.secondary_session, Some(0));
        app.run_command(IntentCommand::Balance).unwrap();
        assert_eq!(app.project.split_ratio, restore::default_split_ratio());
        app.project.workspaces[0].sessions[2].state = AgentState::Blocked;
        app.run_command(IntentCommand::NextAttention).unwrap();
        assert_eq!(app.focused_session().unwrap().id, 3);
        app.project.workspaces[0].sessions[0].completed = true;
        app.run_command(IntentCommand::NextAttention).unwrap();
        assert_eq!(app.focused_session().unwrap().id, 1);
    }

    #[test]
    fn clicking_the_native_routing_indicator_only_restores_crit_keys() {
        let (mut app, _jobs, _events) = interaction_app();
        app.native_keys = true;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        draw_frame(&mut app, &mut terminal);
        let point = app
            .chrome_hits
            .iter()
            .find(|(_, action)| *action == Action::ToggleNative)
            .unwrap()
            .0;
        for _ in 0..2 {
            app.handle(mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                point.x + 1,
                point.y,
            ))
            .unwrap();
            assert!(!app.native_keys);
        }
        app.native_keys = true;
        for (request, expected) in [(1, false), (0, true), (0, false)] {
            let updated = app
                .desktop_palette(crate::desktop_frame::PaletteInput {
                    request,
                    action: crate::desktop_frame::PaletteAction::ExitNativeKeys,
                })
                .unwrap();
            assert_eq!(updated, expected);
        }
        assert!(!app.native_keys);
    }

    #[test]
    fn command_menu_zoom_restores_the_same_pair_and_widths() {
        let (mut app, _jobs, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        app.project.workspaces[0].sessions = (1..=2)
            .map(|id| sleeping_session(&app, directory.path(), id))
            .collect();
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(1);
        app.project.layout = LayoutMode::Vertical;
        app.project.focus_secondary = true;
        app.project.split_ratio = 6200;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 30)).unwrap();
        let paint = |terminal: &mut Terminal<ratatui::backend::TestBackend>, app: &mut App| {
            ui::resize_sessions(app, ratatui::layout::Size::new(140, 30)).unwrap();
            terminal
                .draw(|frame| {
                    ui::draw(frame, app);
                })
                .unwrap();
        };
        paint(&mut terminal, &mut app);
        assert_eq!(app.panes.len(), 2);
        let initial = [app.panes[0].body, app.panes[1].body];
        assert_eq!(app.chrome_hits.len(), 2);
        let menu = app
            .chrome_hits
            .iter()
            .find(|(_, action)| *action == Action::Palette)
            .unwrap()
            .0;
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            menu.x + 1,
            menu.y,
        ))
        .unwrap();
        assert!(matches!(app.modal, Some(Modal::Commands(_))));
        for ch in "zoom".chars() {
            app.handle(key_event(KeyCode::Char(ch))).unwrap();
        }
        app.handle(key_event(KeyCode::Enter)).unwrap();
        paint(&mut terminal, &mut app);
        assert_eq!(app.panes.len(), 1);
        assert_eq!(app.panes[0].session, 1);
        assert!(app.panes[0].body.width > initial[1].width);
        app.handle(key_event(KeyCode::F(6))).unwrap();
        paint(&mut terminal, &mut app);
        assert_eq!(initial, [app.panes[0].body, app.panes[1].body]);
        assert_eq!(app.focused_session().unwrap().id, 2);
        assert!(
            app.focused()
                .sessions
                .iter()
                .all(|s| s.alive.load(Ordering::Acquire))
        );
    }

    #[test]
    fn service_confirmation_and_failed_refresh_stay_with_the_browsed_workspace() {
        let (mut app, _jobs, _events) = interaction_app();
        let selected = crate::overview::Target {
            slot: None,
            workspace: 1,
            session: None,
        };
        let empty = tempfile::tempdir().unwrap();
        let path = empty.path().to_owned();
        app.project.workspaces[1].tree.path = path.clone();
        app.finish_service_job(
            &path,
            Ok(vec![compose::Service {
                name: "web".into(),
                state: "running".into(),
                ..Default::default()
            }]),
        );
        assert!(app.project.workspaces[0].services.rows.is_empty());
        app.service_jobs.insert(path.clone());
        assert!(
            app.service_action(selected, ServiceAction::Stop("web".into()))
                .unwrap()
        );
        assert!(
            app.service_action(selected, ServiceAction::Logs("web".into()))
                .unwrap_err()
                .to_string()
                .contains("No Compose file")
        );
        app.service_jobs.remove(&path);
        assert!(
            !app.service_action(selected, ServiceAction::Stop("web".into()))
                .unwrap()
        );
        let Some(Modal::StopService(dialog)) = app.modal.take() else {
            panic!("expected service confirmation")
        };
        assert_eq!(dialog.workspace, app.project.workspaces[1].instance);
        assert_eq!(dialog.path, path);
        assert_eq!(app.focused_index(), 0);
        app.finish_service_job(&path, Err("Docker unavailable".into()));
        app.confirm_service_stop(&dialog).unwrap();
        assert!(app.service_jobs.is_empty());
        assert!(app.alert.is_some());
        assert!(app.project.workspaces[1].services.rows.is_empty());
        assert!(!app.project.workspaces[1].services.loaded);
        assert_eq!(
            app.project.workspaces[1].services.error.as_deref(),
            Some("Docker unavailable")
        );
        assert_eq!(app.focused_index(), 0);
    }

    #[test]
    fn overview_labels_follow_saved_objects_and_group_close_uses_confirmed_ids() {
        use crate::overview::{Action as BrowserAction, Column, Target};
        let (mut app, _jobs, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        app.project.workspaces[0].sessions = (1..=2)
            .map(|id| sleeping_session(&app, directory.path(), id))
            .collect();
        let target = Target {
            slot: None,
            workspace: 0,
            session: Some(1),
        };
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 22)).unwrap();
        draw_frame(&mut app, &mut terminal);
        for (column, label) in [
            (Column::Project, "Client"),
            (Column::Workspace, "Site"),
            (Column::Session, "Build"),
        ] {
            app.overview_action(BrowserAction::Rename(column, target))
                .unwrap();
            app.modal_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
                .unwrap();
            app.handle(Event::Input(crossterm::event::Event::Paste(
                label.to_owned(),
            )))
            .unwrap();
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
        }
        draw_frame(&mut app, &mut terminal);
        assert!(screen_rows(&terminal)[0].contains("Site"));
        let snapshot = app.snapshot();
        let store = restore::Store::open_in(directory.path()).unwrap();
        store.save(&snapshot).unwrap();
        let restored = store.load().unwrap().unwrap();
        assert_eq!(restored.projects[0].label.as_deref(), Some("Client"));
        let saved = &restored.projects[0].workspaces[0];
        assert_eq!(saved.label.as_deref(), Some("Site"));
        assert_eq!(saved.sessions[0].label, None);
        assert_eq!(saved.sessions[1].label.as_deref(), Some("Build"));

        app.overview_action(BrowserAction::Close(Column::Workspace, target))
            .unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.project.workspaces[0].sessions.len(), 2);
        app.overview_action(BrowserAction::Close(Column::Workspace, target))
            .unwrap();
        let later = sleeping_session(&app, directory.path(), 3);
        app.project.workspaces[0].sessions.push(later);
        app.modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .unwrap();
        let open = &app.project.workspaces[0].sessions;
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, 3);
    }

    #[test]
    fn dashboard_catalog_dispatches_to_the_reviewed_workspace_after_tabs_move() {
        use crate::overview::{Action, Overview, Target};
        let (mut app, jobs, _events) = interaction_app();
        let browser = Overview::open(&app);
        let target = Target {
            slot: None,
            workspace: 1,
            session: None,
        };
        app.overview_action(Action::Commands(target)).unwrap();
        app.remember_overview(&browser);
        let Some(Modal::Commands(palette)) = &mut app.modal else {
            panic!()
        };
        palette.edit(|query| query.push_str("check environment status"));
        app.project.workspaces.swap(0, 1);
        app.project.active = 1;
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert!(
            matches!(jobs.try_recv(), Ok(Job::Check { tree, operation: CheckOperation::Status, .. }) if tree.id == "other")
        );
        assert_eq!(app.focused().tree.id, "main");
        assert!(matches!(app.modal, Some(Modal::Overview(_))));

        app.overview_action(Action::Commands(Target {
            workspace: 0,
            ..target
        }))
        .unwrap();
        app.remember_overview(&browser);
        let Some(Modal::Commands(palette)) = &mut app.modal else {
            panic!()
        };
        palette.edit(|query| query.push_str("check environment status"));
        app.project.close_workspace(0);
        assert!(
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .is_err()
        );
        assert!(jobs.try_recv().is_err());
        app.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert!(matches!(app.modal, Some(Modal::Overview(_))));
    }

    #[test]
    fn canceling_a_dashboard_worktree_form_preserves_the_active_terminal() {
        use crate::overview::{Action, Overview, Target};
        let (mut app, _jobs, _events) = interaction_app();
        let browser = Overview::open(&app);
        let target = Target {
            slot: None,
            workspace: 1,
            session: None,
        };
        app.overview_action(Action::Command(IntentCommand::NewWorktree, target))
            .unwrap();
        app.remember_overview(&browser);
        assert!(
            matches!(&app.modal, Some(Modal::NewWorktree {repository, ..}) if repository.root.ends_with("other"))
        );
        assert_eq!(app.focused().tree.id, "main");
        app.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert!(app.tool_dialog.is_none());
        assert!(matches!(app.modal, Some(Modal::Overview(_))));
    }

    #[test]
    fn overview_closes_only_the_selected_empty_tab_for_a_repeated_folder() {
        let (mut app, _queued, _events) = interaction_app();
        let tree = app.project.workspaces[0].tree.clone();
        let first = app.project.workspaces[0].instance;
        app.project.workspaces.push(Workspace::new(tree));
        app.run_command(IntentCommand::Overview).unwrap();
        for key in [
            KeyCode::Right,
            KeyCode::End,
            KeyCode::Char('x'),
            KeyCode::Char('y'),
        ] {
            app.modal_key(KeyEvent::new(key, KeyModifiers::NONE))
                .unwrap();
        }
        assert_eq!(app.project.workspaces.len(), 2);
        assert_eq!(app.project.workspaces[0].instance, first);
        assert!(matches!(app.modal, Some(Modal::Overview(_))));
    }

    #[test]
    fn cleanup_confirmation_stays_with_its_worktree_and_revalidates_open_panes() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, jobs, _events) = worktree_pane_app(directory.path());
        let input = |app: &mut App, key| {
            app.modal_key(KeyEvent::new(key, KeyModifiers::NONE))
                .unwrap()
        };
        app.run_command(IntentCommand::Overview).unwrap();
        input(&mut app, KeyCode::Char('d'));
        input(&mut app, KeyCode::Down);
        input(&mut app, KeyCode::Enter);
        assert!(
            matches!(&app.modal, Some(Modal::Cleanup(dialog)) if dialog.step == CleanupStep::Confirm && dialog.tree().unwrap().id == "feature/login")
        );
        // Completion of a preceding row's cleanup must not shift confirmation to its neighbour.
        app.handle(Event::Removed {
            tree: "other".into(),
            result: Ok(()),
            scratch: None,
        })
        .unwrap();
        let feature = app
            .project
            .trees
            .iter()
            .find(|tree| tree.id == "feature/login")
            .unwrap()
            .clone();
        let mut open = Workspace::new(feature.clone());
        open.sessions
            .push(sleeping_session(&app, directory.path(), 90));
        app.project.workspaces.push(open);
        input(&mut app, KeyCode::Char('y'));
        assert!(jobs.try_recv().is_err());
        assert!(
            app.alert
                .as_ref()
                .is_some_and(|alert| alert.text.contains("open panes"))
        );
        app.alert = None;
        app.project.workspaces.pop();
        input(&mut app, KeyCode::Enter);
        input(&mut app, KeyCode::Char('y'));
        let Job::Remove { tree, .. } = jobs.try_recv().unwrap() else {
            panic!("expected removal")
        };
        assert_eq!(tree.id, feature.id);
        input(&mut app, KeyCode::Esc);
        assert!(matches!(&app.modal, Some(Modal::Overview(_))));
        assert!(
            app.ensure_checkout_available(&tree.path.join("subfolder"))
                .is_err()
        );
        app.handle(Event::Removed {
            tree: tree.id,
            result: Err("dirty".into()),
            scratch: None,
        })
        .unwrap();
        app.ensure_checkout_available(&feature.path).unwrap();
    }

    #[test]
    fn shared_panes_route_focus_resize_and_close_to_distinct_sessions() {
        for close_secondary in [false, true] {
            let (mut app, _queued, _events) = interaction_app();
            let directory = tempfile::tempdir().unwrap();
            for id in 1..=2 {
                app.project.workspaces[0].sessions.push(
                    Session::spawn(
                        id,
                        "shell",
                        None,
                        directory.path(),
                        &app.socket,
                        app.tx.clone(),
                        10,
                        40,
                        Some(("/bin/sleep".into(), vec!["30".into()])),
                        false,
                        None,
                    )
                    .unwrap(),
                );
            }
            app.project.layout = LayoutMode::Vertical;
            app.project.secondary = Some(0);
            app.project.secondary_session = Some(1);
            app.project.split_ratio = 6_000;
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
            ui::resize_sessions(&mut app, ratatui::layout::Size::new(120, 24)).unwrap();
            terminal
                .draw(|frame| {
                    ui::draw(frame, &mut app);
                })
                .unwrap();
            for pane in &app.panes {
                assert_eq!(
                    app.project.workspaces[0].sessions[pane.session]
                        .parser
                        .lock()
                        .screen()
                        .size(),
                    (pane.body.height, pane.body.width)
                );
            }
            assert!(app.handle(Event::Dirty(1)).unwrap());
            assert!(app.handle(Event::Dirty(2)).unwrap());
            for side in [1, 0] {
                let body = app.panes[side].body;
                app.handle(Event::Input(crossterm::event::Event::Mouse(
                    crossterm::event::MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column: body.x + 1,
                        row: body.y + 1,
                        modifiers: KeyModifiers::NONE,
                    },
                )))
                .unwrap();
                assert_eq!(app.focused_session().unwrap().id, side as u64 + 1);
            }
            app.project.focus_secondary = true;
            ui::resize_sessions(&mut app, ratatui::layout::Size::new(40, 10)).unwrap();
            assert_eq!(
                app.focused_session().unwrap().parser.lock().screen().size(),
                (9, 38)
            );
            // Selecting a session already visible in the peer moves focus, not its PTY.
            app.action(Action::FocusSession(0)).unwrap();
            assert!(!app.project.focus_secondary);
            assert_eq!(app.project.secondary_session, Some(1));
            app.project.focus_secondary = close_secondary;
            let peer = if close_secondary { 1 } else { 2 };
            app.action(Action::CloseSession).unwrap();
            app.modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
                .unwrap();
            assert_eq!(app.focused_session().unwrap().id, peer);
            assert_eq!(app.focused().sessions.len(), 1);
            assert!(app.project.layout == LayoutMode::Full);
            assert!(app.project.secondary.is_none());
            assert!(app.project.secondary_session.is_none());
        }
    }

    #[test]
    fn frame_pacing_preserves_typing_and_tab_motion_during_streaming() {
        let ms = Duration::from_millis;
        for streaming in [false, true] {
            for since_typed in [Duration::ZERO, STREAMING_GAP] {
                for revealing in [false, true] {
                    assert_eq!(
                        frame_interval(false, streaming, since_typed, revealing),
                        ms(if revealing { 16 } else { 100 })
                    );
                }
            }
        }
        assert_eq!(frame_interval(true, false, STREAMING_GAP, false), ms(16));
        assert_eq!(frame_interval(true, true, Duration::ZERO, false), ms(16));
        // Mouse selection and the tail of a keyboard reveal both run after the typing grace.
        assert_eq!(frame_interval(true, true, STREAMING_GAP, true), ms(16));
        assert_eq!(frame_interval(true, true, STREAMING_GAP, false), ms(33));
    }

    #[test]
    fn held_frames_wait_for_the_app_to_finish_painting() {
        let (mut app, _queued, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        app.project.workspaces[0].sessions.push(
            Session::spawn(
                1,
                "shell",
                None,
                directory.path(),
                &app.socket,
                app.tx.clone(),
                10,
                40,
                Some(("/bin/sleep".into(), vec!["30".into()])),
                false,
                None,
            )
            .unwrap(),
        );
        // Before a frame has said what it draws, nothing is held.
        assert!(app.frame_hold(false).is_zero());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        ui::resize_sessions(&mut app, ratatui::layout::Size::new(120, 24)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        assert!(!app.panes.is_empty());
        assert!(app.frame_hold(false).is_zero());
        let parser = app.project.workspaces[0].sessions[0].parser.clone();
        parser.lock().process(b"\x1b[?2026h");
        assert!(!app.frame_hold(false).is_zero());
        parser.lock().process(b"\x1b[?2026l");
        assert!(app.frame_hold(false).is_zero());
        // A layout change empties `panes`; the frame still waits for the sessions it will draw.
        parser.lock().process(b"\x1b[?2026h");
        assert!(!app.frame_hold(false).is_zero());
        app.panes.clear();
        assert!(!app.frame_hold(false).is_zero());
        // Without that list it falls back to what the last frame drew, and with neither, holds
        // nothing.
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        app.next_panes.clear();
        assert!(!app.frame_hold(false).is_zero());
        app.panes.clear();
        assert!(app.frame_hold(false).is_zero());
    }

    #[test]
    fn overview_header_rule_is_continuous_on_the_first_frame() {
        for (width, height) in [(120, 32), (45, 16)] {
            let (mut app, _jobs, _events) = interaction_app();
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            app.action(Action::Overview).unwrap();
            let frame = terminal
                .draw(|frame| {
                    ui::draw(frame, &mut app);
                })
                .unwrap();
            let buffer = frame.buffer;
            let row = 1 + u16::from(height >= 20);
            let line: String = (0..width).map(|x| buffer[(x, row)].symbol()).collect();
            let rule = line.trim();
            assert!(rule.chars().count() >= usize::from(width - 6));
            let tail = rule.strip_prefix("Local").expect("local device tab");
            assert!(tail.chars().all(|c| c == '─'), "{line}");
        }
    }

    #[test]
    fn overview_animation_ticks_only_while_visible_and_focused() {
        for native in [false, true] {
            let (mut app, _queued, _events) = interaction_app();
            app.window_colors = Some(kitty::WindowColors {
                background: [32; 3],
                foreground: [224; 3],
            });
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();
            let mut paint = |app: &mut App| {
                let mut tick = None;
                terminal
                    .draw(|frame| {
                        tick = ui::draw_window(frame, app, native);
                    })
                    .unwrap();
                tick
            };
            app.action(Action::Overview).unwrap();
            assert!(paint(&mut app).is_some());
            assert!(app.navigation_animating());
            app.handle(focus_event(false)).unwrap();
            assert!(!app.navigation_animating());
            assert!(paint(&mut app).is_none());
            app.handle(focus_event(true)).unwrap();
            app.modal_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE))
                .unwrap();
            assert!(paint(&mut app).is_some());
            app.show_alert("Notice", "Dismiss to continue");
            assert!(paint(&mut app).is_none());
            assert!(!app.navigation_animating());
            app.alert = None;
            app.modal_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE))
                .unwrap();
            assert!(paint(&mut app).is_none());
            assert!(!app.navigation_animating());
        }
    }

    #[test]
    fn overview_waits_only_for_its_selected_preview_to_finish_painting() {
        let (mut app, _queued, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        let first = sleeping_session(&app, directory.path(), 1);
        let second = sleeping_session(&app, directory.path(), 2);
        let first_parser = first.parser.clone();
        let second_parser = second.parser.clone();
        app.project.workspaces[0].sessions.extend([first, second]);
        app.action(Action::Overview).unwrap();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        first_parser.lock().process(b"\x1b[?2026h");
        assert!(!app.frame_hold(false).is_zero());
        for key in ['l', 'l', 'j'] {
            app.modal_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE))
                .unwrap();
        }
        assert!(app.frame_hold(false).is_zero());
        second_parser.lock().process(b"\x1b[?2026h");
        assert!(!app.frame_hold(false).is_zero());
        app.modal_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.frame_hold(false).is_zero());
    }

    #[test]
    fn layout_changes_wait_for_the_pane_to_repaint() {
        let (mut app, _queued, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        let session = sleeping_session(&app, directory.path(), 1);
        let parser = session.parser.clone();
        app.project.workspaces[0].sessions.push(session);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        draw_frame(&mut app, &mut terminal);
        assert_eq!(parser.lock().screen().size(), (22, 116));

        // A pane that has painted nothing shows a placeholder, so no resize holds its frame.
        app.handle(key_event(KeyCode::F(2))).unwrap();
        ui::resize_sessions(&mut app, terminal.size().unwrap()).unwrap();
        assert_eq!(parser.lock().screen().size(), (22, 76));
        assert!(app.frame_hold(false).is_zero());
        draw_frame(&mut app, &mut terminal);

        // One that has painted is held, though the layout change emptied `panes`.
        app.project.workspaces[0].sessions[0].mark_output();
        app.handle(key_event(KeyCode::F(2))).unwrap();
        assert!(app.panes.is_empty());
        assert!(!ui::resize_sessions(&mut app, terminal.size().unwrap()).unwrap());
        assert_eq!(parser.lock().screen().size(), (22, 116));
        assert_eq!(app.next_panes, [(0, 0)]);
        assert!(!app.frame_hold(false).is_zero());
        // The pointer resizes a dragged divider's panes with every move; they are not waited for.
        app.split_drag = Some(SplitDrag {
            cut: crate::tiles::Cut {
                axis: crate::tiles::Axis::Columns,
                tracks: 2,
                edge: 1,
            },
            offset: 0,
        });
        assert!(app.frame_hold(false).is_zero());
        app.split_drag = None;
        assert!(!app.frame_hold(false).is_zero());
        draw_frame(&mut app, &mut terminal);
        let drawn = ui::resize_sessions(&mut app, terminal.size().unwrap()).unwrap();
        assert!(drawn);
        assert!(app.frame_hold(drawn).is_zero());
        parser.lock().process(b"\x1b[?2026h");
        assert!(!app.frame_hold(drawn).is_zero());
        parser.lock().process(b"\x1b[?2026l");
        // Once its app has repainted and gone quiet, the frame is drawn.
        app.project.workspaces[0].sessions[0].note_output();
        std::thread::sleep(Duration::from_millis(40));
        assert!(app.frame_hold(false).is_zero());
    }

    #[test]
    fn shell_checkpoint_survives_a_stale_agent_identity() {
        let (mut app, _jobs, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        let mut shell = sleeping_session(&app, directory.path(), 1);
        shell.resume = Some("previous-chat".into());
        app.project.workspaces[0].sessions.push(shell);
        app.state_dirty = true;
        let mut store = Some(restore::Store::open_in(directory.path()).unwrap());
        assert!(!app.checkpoint(&mut store));
        let saved = store.unwrap().load().unwrap().unwrap();
        let session = &saved.projects[0].workspaces[0].sessions[0];
        assert_eq!(session.kind, "shell");
        assert!(session.resume.is_none());
    }

    #[test]
    fn shared_snapshot_remaps_sessions_and_never_restores_duplicate_terminals() {
        let (mut app, _queued, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        app.project.workspaces.truncate(1);
        for id in 1..=3 {
            app.project.workspaces[0].sessions.push(
                Session::spawn(
                    id,
                    "shell",
                    None,
                    directory.path(),
                    &app.socket,
                    app.tx.clone(),
                    10,
                    40,
                    Some(("/bin/sleep".into(), vec!["30".into()])),
                    false,
                    None,
                )
                .unwrap(),
            );
        }
        app.project.workspaces[0].sessions[0].kind = "logs".into();
        app.project.workspaces[0].selected = 1;
        app.project.layout = LayoutMode::Horizontal;
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(2);
        app.project.focus_secondary = true;
        let store = restore::Store::open_in(directory.path()).unwrap();
        let snapshot = app.snapshot();
        assert_eq!(snapshot.projects[0].workspaces[0].selected, 0);
        assert_eq!(snapshot.projects[0].secondary_session, Some(1));
        store.save(&snapshot).unwrap();
        assert_eq!(store.load().unwrap(), Some(snapshot));

        app.project.secondary_session = Some(0);
        let snapshot = app.snapshot();
        assert_eq!(snapshot.projects[0].layout, restore::SavedLayout::Full);
        assert!(snapshot.projects[0].secondary_session.is_none());
        store.save(&snapshot).unwrap();
        assert_eq!(store.load().unwrap(), Some(snapshot));

        // A focused terminal that is not restorable must not collapse the split when its
        // peer is the first restorable one: shell B leads and shell A follows.
        app.project.workspaces[0].sessions[0].kind = "shell".into();
        app.project.workspaces[0].sessions[1].kind = "logs".into();
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary_session = Some(0);
        let snapshot = app.snapshot();
        assert_eq!(snapshot.projects[0].layout, restore::SavedLayout::Vertical);
        assert_eq!(snapshot.projects[0].workspaces[0].selected, 1);
        assert_eq!(snapshot.projects[0].secondary_session, Some(0));
        store.save(&snapshot).unwrap();
        assert_eq!(store.load().unwrap(), Some(snapshot));
    }

    #[test]
    fn inactive_terminal_split_restores_remapped_sessions_and_drops_missing_peers() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        app.project = Project::terminal(directory.path()).unwrap();
        for id in 1..=4 {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[0].sessions.push(session);
        }
        // Logs are not restorable, so every saved session index shifts.
        app.project.workspaces[0].sessions[0].kind = "logs".into();
        app.project.workspaces[0].selected = 1;
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(2);
        app.project.layout = LayoutMode::Horizontal;
        app.project.split_ratio = 6_500;
        app.focus_tab(None, 0, Some(3)).unwrap();
        let snapshot = app.snapshot();
        assert_eq!(snapshot.projects[0].layout, restore::SavedLayout::Full);
        let saved = &snapshot.projects[0].workspaces[0].terminal_splits[0];
        assert_eq!((saved.primary, saved.secondary), (0, 1));
        for missing_primary in [false, true] {
            let mut next = 100;
            let mut skipped = Vec::new();
            let restored = restore_project(
                &snapshot.projects[0],
                None,
                &Settings::default(),
                &mut Ok(integration::OpencodeChats::default()),
                &mut |_, _, cwd| {
                    next += 1;
                    if missing_primary && next == 101 {
                        anyhow::bail!("session unavailable");
                    }
                    Ok(sleeping_session(&app, cwd, next))
                },
                &mut skipped,
                &mut LinkIds::new(),
            )
            .unwrap();
            app.project = restored;
            assert_eq!(app.focused_session().unwrap().id, 103);
            assert_eq!(app.project.layout, LayoutMode::Full);
            app.focus_tab(None, 0, Some(0)).unwrap();
            if missing_primary {
                assert_eq!(skipped.len(), 1);
                assert_eq!(app.focused_session().unwrap().id, 102);
                assert_eq!(app.project.layout, LayoutMode::Full);
                assert!(app.project.workspaces[0].terminal_splits.is_empty());
            } else {
                assert!(skipped.is_empty());
                assert_eq!(app.project.layout, LayoutMode::Horizontal);
                assert_eq!(app.project.split_ratio, 6_500);
                assert_eq!(app.focused_session().unwrap().id, 101);
                assert_eq!(app.project.pane_session(true), 1);
                // A hidden peer exiting cannot reattach the surviving shell to a new tab.
                app.focus_tab(None, 0, Some(2)).unwrap();
                app.project.remove_session(0, 0);
                app.focus_tab(None, 0, Some(0)).unwrap();
                assert_eq!(app.focused_session().unwrap().id, 102);
                assert_eq!(app.project.layout, LayoutMode::Full);
            }
        }
    }

    #[test]
    fn a_failed_primary_session_restores_the_visible_peer_at_full_width() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        app.project = Project::terminal(directory.path()).unwrap();
        for id in 1..=3 {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[0].sessions.push(session);
        }
        app.project.workspaces[0].selected = 1;
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(2);
        app.project.layout = LayoutMode::Vertical;
        let snapshot = app.snapshot();
        let mut spawned = 0;
        let mut skipped = Vec::new();
        let restored = restore_project(
            &snapshot.projects[0],
            None,
            &Settings::default(),
            &mut Ok(integration::OpencodeChats::default()),
            &mut |_, _, cwd| {
                spawned += 1;
                anyhow::ensure!(spawned != 2, "primary unavailable");
                Ok(sleeping_session(&app, cwd, spawned))
            },
            &mut skipped,
            &mut LinkIds::new(),
        )
        .unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(restored.layout, LayoutMode::Full);
        let open = &restored.workspaces[restored.active];
        assert_eq!(open.sessions[open.selected].id, 3);
    }

    #[test]
    fn deletion_refusal_survives_background_check_status_updates() {
        let (mut app, _queued, _events) = interaction_app();
        app.project.active = 1;
        app.action(Action::CloseWorktree).unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        // The worker checks current Docker state, not the cached environment.
        assert!(matches!(
            &app.modal,
            Some(Modal::Removal { error: None, .. })
        ));
        app.handle(Event::Removed {
            tree: "other".into(),
            result: Err("Docker environment is running".into()),
            scratch: None,
        })
        .unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::Removal { tree, error: Some(_), .. }) if tree == "other")
        );
        app.handle(Event::ChecksChanged(Vec::new())).unwrap();
        assert!(matches!(
            &app.modal,
            Some(Modal::Removal { error: Some(_), .. })
        ));
        assert_eq!(app.focused().tree.id, "other");
        assert_eq!(app.project.workspaces.len(), 2);
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert!(app.modal.is_none());
        assert_eq!(app.project.workspaces.len(), 2);
    }

    #[test]
    fn deletion_waits_for_result_and_keeps_a_failed_checkout_open() {
        let (mut app, _queued, _events) = interaction_app();
        app.project.active = 1;
        app.action(Action::CloseWorktree).unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        // The checkout is being removed: nothing else may start Docker work on it.
        assert!(app.project.workspaces[1].removing);
        for visible in [true, false] {
            app.interaction_visible = visible;
            // Only Esc leaves the progress dialog; other keys cannot answer it early.
            app.handle(Event::Input(crossterm::event::Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            ))))
            .unwrap();
            assert!(matches!(
                &app.modal,
                Some(Modal::Removal { error: None, .. })
            ));
            assert_eq!(app.project.workspaces.len(), 2);
        }
        app.handle(Event::Removed {
            tree: "other".into(),
            result: Err("local changes".into()),
            scratch: None,
        })
        .unwrap();
        assert!(matches!(
            &app.modal,
            Some(Modal::Removal { error: Some(_), .. })
        ));
        assert_eq!(app.focused().tree.id, "other");
        assert!(!app.project.workspaces[1].removing);
        app.interaction_visible = true;
        app.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert!(app.modal.is_none());
        assert_eq!(app.project.workspaces.len(), 2);
    }

    #[test]
    fn escaped_removal_finishes_in_background() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = interaction_app();
        // The surviving tab already has a session, so closing the focused one spawns nothing.
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(session);
        app.project.active = 1;
        let escape = || {
            Event::Input(crossterm::event::Event::Key(KeyEvent::new(
                KeyCode::Esc,
                KeyModifiers::NONE,
            )))
        };
        let delete = |app: &mut App| {
            app.action(Action::CloseWorktree).unwrap();
            for code in [KeyCode::Up, KeyCode::Enter] {
                app.modal_key(KeyEvent::new(code, KeyModifiers::NONE))
                    .unwrap();
            }
            assert!(matches!(
                &app.modal,
                Some(Modal::Removal { error: None, .. })
            ));
            assert!(matches!(queued.recv().unwrap(), Job::Remove { .. }));
        };

        // A refusal after Esc is still actionable without reopening the progress dialog.
        delete(&mut app);
        app.handle(escape()).unwrap();
        assert!(app.modal.is_none());

        app.handle(Event::Removed {
            tree: "other".into(),
            result: Err("local changes".into()),
            scratch: None,
        })
        .unwrap();
        assert!(app.modal.is_none());
        assert!(app.alert.is_some());
        app.handle(escape()).unwrap();

        assert_eq!(app.project.workspaces.len(), 2);

        // Success still closes the tab, whichever Esc path hid the dialog.
        delete(&mut app);
        app.interaction_visible = false;
        app.handle(escape()).unwrap();
        app.interaction_visible = true;
        assert!(app.modal.is_none());
        app.handle(Event::Removed {
            tree: "other".into(),
            result: Ok(()),
            scratch: None,
        })
        .unwrap();
        assert_eq!(app.project.workspaces.len(), 1);
        assert_eq!(app.focused().tree.id, "main");
    }

    #[test]
    fn metadata_events_update_workspace_labels_without_changing_split_sessions() {
        let (mut app, _queued, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        let session = Session::spawn(
            1,
            "shell",
            None,
            directory.path(),
            &directory.path().join("unused.sock"),
            app.tx.clone(),
            22,
            100,
            Some((
                "/bin/sh".into(),
                vec!["-c".into(), "IFS= read -r line".into()],
            )),
            false,
            None,
        )
        .unwrap();
        let parser = session.parser.clone();
        let alive = session.alive.clone();
        app.project.workspaces[0].sessions.push(session);
        let (mut background, _, _) = interaction_app();
        background.project.name = "background".into();
        background.project.order = 1;
        background.project.repository = Some(worktree::Repository {
            root: PathBuf::from("/background"),
            common_dir: PathBuf::from("/background/.git"),
        });
        for workspace in &mut background.project.workspaces {
            workspace.tree.id = format!("background-{}", workspace.tree.id);
            workspace.tree.path = PathBuf::from("/background").join(&workspace.tree.id);
        }
        app.saved_projects.push(background.project);
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary = Some(1);
        app.project.focus_secondary = true;
        app.project.split_ratio = 6_500;

        let mut switched = app.project.workspaces[0].tree.clone();
        switched.branch = "switched".into();
        let mut detached = app.project.workspaces[1].tree.clone();
        detached.branch.clear();
        detached.head = "0123456789abcdef".into();
        let mut renamed = app.saved_projects[0].workspaces[0].tree.clone();
        renamed.branch = "renamed".into();
        let listings = vec![
            (
                PathBuf::from("/interaction-fixture/.git"),
                vec![switched, detached],
            ),
            (PathBuf::from("/background/.git"), vec![renamed]),
        ];
        assert!(app.handle(Event::Metadata(listings)).unwrap());
        assert_eq!(app.project.active, 0);
        assert_eq!(app.project.secondary, Some(1));
        assert!(app.project.focus_secondary);
        assert!(app.project.layout == LayoutMode::Vertical);
        assert_eq!(app.project.split_ratio, 6_500);
        assert_eq!(app.saved_projects[0].workspaces[0].label(), "renamed");

        assert_eq!(app.project.workspaces[0].sessions.len(), 1);
        assert_eq!(app.project.workspaces[0].selected, 0);
        assert_eq!(app.project.workspaces[0].sessions[0].id, 1);
        assert!(Arc::ptr_eq(
            &app.project.workspaces[0].sessions[0].parser,
            &parser
        ));
        assert!(Arc::ptr_eq(
            &app.project.workspaces[0].sessions[0].alive,
            &alive
        ));

        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(160, 24)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let row = |y| {
            (0..160)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        };
        assert_eq!(app.project.workspaces[0].label(), "switched");
        assert!(row(0).contains("switched"));
        assert!(row(0).contains("detached HEAD"));
        assert!(row(0).contains("renamed"));
        assert_eq!(row(1), "─".repeat(160));
        assert!(row(2).contains("shell #1"));
        assert!(row(2).contains("Terminal"));
        assert!(!row(2).contains("detached HEAD"));
        assert!(!app.handle(Event::Metadata(Vec::new())).unwrap());
        assert_eq!(app.project.workspaces[1].label(), "detached HEAD");
    }

    #[test]
    fn idle_wait_uses_existing_deadlines_and_sleeps_through_pending_jobs() {
        let (mut app, queue, _) = interaction_app();
        let poll = app.metadata_checked + App::METADATA_INTERVAL;
        assert_eq!(app.maintenance_deadline(), Some(poll));
        app.request_metadata();
        assert!(app.maintenance_deadline().is_none());
        let tmp = tempfile::tempdir().unwrap();
        app.sandbox = Some(Sandbox::at(tmp.path(), false));
        app.clean_sandbox(); // The Git poll occupies the worker queue.
        assert!(app.sandbox_due > Instant::now());
        assert_eq!(app.maintenance_deadline(), Some(app.sandbox_due));
        queue.recv().unwrap();
        app.sandbox_due = Instant::now();
        app.clean_sandbox();
        assert!(app.maintenance_deadline().is_none());
        app.apply_metadata(vec![]);
        let git = app.project.repository.take();
        assert!(app.maintenance_deadline().is_none());
        let mut other = Project::terminal(tmp.path()).unwrap();
        other.repository = git;
        app.saved_projects.push(other);
        assert_eq!(
            app.maintenance_deadline(),
            Some(app.metadata_checked + App::METADATA_INTERVAL)
        );
    }

    #[test]
    fn metadata_polling_keeps_only_one_refresh_in_flight() {
        let (mut app, queued, _events) = interaction_app();
        app.refresh_metadata();
        assert!(matches!(
            queued.try_recv().unwrap(),
            Job::RefreshMetadata(_)
        ));
        app.metadata_checked = Instant::now() - App::METADATA_INTERVAL;
        app.refresh_metadata();
        assert!(queued.try_recv().is_err());
        assert!(!app.handle(Event::Metadata(Vec::new())).unwrap());
        app.refresh_metadata();
        assert!(queued.try_recv().is_err());
        app.metadata_checked = Instant::now() - App::METADATA_INTERVAL;
        app.refresh_metadata();
        assert!(matches!(
            queued.try_recv().unwrap(),
            Job::RefreshMetadata(_)
        ));
    }

    #[test]
    fn git_polls_slow_down_without_focus_and_catch_up_when_it_returns() {
        let (mut app, queued, _events) = interaction_app();
        assert_eq!(app.metadata_interval(), Duration::from_secs(1));
        assert!(app.handle(focus_event(false)).unwrap());
        assert_eq!(app.metadata_interval(), Duration::from_secs(10));
        // A poll two seconds old is due in a focused window, not in one without focus.
        app.metadata_checked = Instant::now() - Duration::from_secs(2);
        app.refresh_metadata();
        assert!(queued.try_recv().is_err());
        app.metadata_checked = Instant::now() - App::UNFOCUSED_METADATA_INTERVAL;
        app.refresh_metadata();
        assert!(matches!(queued.try_recv(), Ok(Job::RefreshMetadata(_))));
        assert!(!app.handle(Event::Metadata(Vec::new())).unwrap());
        // Focus coming back polls at once, though the last poll has only just ended.
        assert!(app.handle(focus_event(true)).unwrap());
        assert!(matches!(queued.try_recv(), Ok(Job::RefreshMetadata(_))));
        assert_eq!(app.metadata_interval(), Duration::from_secs(1));
    }

    #[test]
    fn split_grip_drag_resizes_both_panes_without_changing_focus() {
        // Either pane-edge grip must grab without a one-column jump.
        for grab in 0..2 {
            let (mut app, _queued, _events) = interaction_app();
            app.project.layout = LayoutMode::Vertical;
            app.project.secondary = Some(1);
            app.project.focus_secondary = true;
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
            terminal
                .draw(|frame| {
                    ui::draw(frame, &mut app);
                })
                .unwrap();
            let handle = app.split_dividers[0].handle;
            let mouse = |kind, column, row| {
                Event::Input(crossterm::event::Event::Mouse(
                    crossterm::event::MouseEvent {
                        kind,
                        column,
                        row,
                        modifiers: KeyModifiers::NONE,
                    },
                ))
            };
            let initial_ratio = app.project.split_ratio;
            app.handle(mouse(
                MouseEventKind::Down(MouseButton::Left),
                handle.x + grab,
                handle.y,
            ))
            .unwrap();
            app.handle(mouse(
                MouseEventKind::Drag(MouseButton::Left),
                handle.x + grab,
                handle.y,
            ))
            .unwrap();
            assert_eq!(app.project.split_ratio, initial_ratio);
            app.handle(mouse(MouseEventKind::Drag(MouseButton::Left), 78 + grab, 0))
                .unwrap();
            terminal
                .draw(|frame| {
                    ui::draw(frame, &mut app);
                })
                .unwrap();
            assert_eq!(app.split_dividers[0].track.x, 79);
            assert_eq!(app.panes[0].body.width, 77);
            assert_eq!(app.panes[1].body.width, 39);
            assert!(app.project.focus_secondary);
            assert!(app.selection.is_none());

            // Capture continues outside the grip, but neither pane can collapse.
            app.handle(mouse(MouseEventKind::Drag(MouseButton::Left), 0, 0))
                .unwrap();
            terminal
                .draw(|frame| {
                    ui::draw(frame, &mut app);
                })
                .unwrap();
            assert_eq!(app.panes[0].body.width, 26);
            app.handle(mouse(
                MouseEventKind::Up(MouseButton::Left),
                u16::MAX,
                u16::MAX,
            ))
            .unwrap();
            terminal
                .draw(|frame| {
                    ui::draw(frame, &mut app);
                })
                .unwrap();
            assert_eq!(app.panes[1].body.width, 26);
            assert!(app.split_drag.is_none());
            let released = app.project.split_ratio;
            app.handle(mouse(MouseEventKind::Drag(MouseButton::Left), 0, 0))
                .unwrap();
            assert_eq!(app.project.split_ratio, released);
        }
    }

    #[test]
    fn stack_and_grid_edges_resize_the_real_panes_and_survive_balancing_and_zoom() {
        use crate::tiles::{Axis, Cut};
        let (mut app, _jobs, _events) = interaction_app();
        let dir = tempfile::tempdir().unwrap();
        app.project.workspaces[0].sessions = (1..=9)
            .map(|id| sleeping_session(&app, dir.path(), id))
            .collect();
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(1);
        app.project.layout = LayoutMode::Horizontal;
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(162, 54)).unwrap();
        let drag = |app: &mut App, term: &mut Terminal<ratatui::backend::TestBackend>, cut, to| {
            draw_frame(app, term);
            let d = app
                .split_dividers
                .iter()
                .find(|d| d.cut == cut)
                .copied()
                .unwrap();
            let (x, y) = (d.track.x, d.track.y);
            app.handle(mouse_event(MouseEventKind::Down(MouseButton::Left), x, y))
                .unwrap();
            let target = match cut.axis {
                Axis::Columns => (to, y),
                Axis::Rows => (x, to),
            };
            app.handle(mouse_event(
                MouseEventKind::Up(MouseButton::Left),
                target.0,
                target.1,
            ))
            .unwrap();
            draw_frame(app, term);
            assert!(app.split_drag.is_none());
            for p in &app.panes {
                let sess = &app.project.workspaces[p.workspace].sessions[p.session];
                assert_eq!(
                    sess.parser.lock().screen().size(),
                    (p.body.height, p.body.width)
                );
            }
        };
        drag(&mut app, &mut term, Cut::pair(Axis::Rows), 0);
        assert_eq!(app.panes[0].area.height, 6);
        let saved = app.snapshot();
        let project = &saved.projects[saved.active_project];
        assert_eq!(project.height_ratio, app.project.height_ratio);
        assert_eq!(
            project.workspaces[0].terminal_splits[0].height_ratio,
            project.height_ratio
        );
        app.run_command(IntentCommand::Balance).unwrap();
        draw_frame(&mut app, &mut term);
        assert!(app.panes[0].area.height.abs_diff(app.panes[1].area.height) <= 1);
        app.project.tiled = true;
        draw_frame(&mut app, &mut term);
        assert_eq!(app.panes.len(), 9);
        let right = app.panes[2].area;
        drag(
            &mut app,
            &mut term,
            Cut {
                axis: Axis::Columns,
                tracks: 3,
                edge: 1,
            },
            150,
        );
        assert_eq!(app.panes[1].area.width, 28);
        assert_eq!(app.panes[2].area, right);
        drag(
            &mut app,
            &mut term,
            Cut {
                axis: Axis::Rows,
                tracks: 3,
                edge: 2,
            },
            54,
        );
        assert_eq!(app.panes[8].area.height, 6);
        assert_eq!(app.panes[3].area.width, app.panes[0].area.width);
        let geometry: Vec<_> = app.panes.iter().map(|p| p.area).collect();
        let saved = app.snapshot();
        assert_eq!(
            saved.projects[saved.active_project].grid_sizes,
            app.project.grid_sizes
        );
        assert!(!app.project.grid_sizes.is_empty());
        app.action(Action::Zoom).unwrap();
        draw_frame(&mut app, &mut term);
        assert!(app.split_dividers.is_empty());
        app.action(Action::Zoom).unwrap();
        draw_frame(&mut app, &mut term);
        assert_eq!(
            geometry,
            app.panes.iter().map(|p| p.area).collect::<Vec<_>>()
        );
        app.run_command(IntentCommand::Balance).unwrap();
        assert!(app.project.grid_sizes.is_empty());
    }

    #[test]
    fn split_drag_cannot_survive_resize_or_closing_a_pane() {
        let (mut app, _queued, _events) = interaction_app();
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary = Some(1);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let mouse = |kind, column, row| {
            Event::Input(crossterm::event::Event::Mouse(
                crossterm::event::MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            ))
        };
        let handle = app.split_dividers[0].handle;
        app.handle(mouse(
            MouseEventKind::Down(MouseButton::Left),
            handle.x,
            handle.y,
        ))
        .unwrap();
        app.handle(Event::Input(crossterm::event::Event::Resize(40, 10)))
            .unwrap();
        let ratio = app.project.split_ratio;
        app.handle(mouse(MouseEventKind::Drag(MouseButton::Left), 0, 0))
            .unwrap();
        assert_eq!(app.project.split_ratio, ratio);
        assert!(app.split_drag.is_none());
        let mut small = Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
        small
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        assert!(app.split_dividers.is_empty());
        assert_eq!(app.panes.len(), 1);

        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let handle = app.split_dividers[0].handle;
        app.handle(mouse(
            MouseEventKind::Down(MouseButton::Left),
            handle.x,
            handle.y,
        ))
        .unwrap();
        app.close_workspace();
        app.handle(mouse(MouseEventKind::Drag(MouseButton::Left), 0, 0))
            .unwrap();
        assert_eq!(app.project.split_ratio, ratio);
        assert!(app.split_dividers.is_empty());
        assert!(app.split_drag.is_none());
    }

    #[test]
    fn completed_local_preparation_releases_source_even_when_docker_fails() {
        let (mut app, _queued, _events) = interaction_app();
        let source = PathBuf::from("/interaction-fixture/source");
        app.project.workspaces[0].source = Some(source.clone());
        app.handle(Event::CheckResult {
            tree: "main".into(),
            operation: CheckOperation::Request,
            prepared: false,
            result: Err("missing local input".into()),
        })
        .unwrap();
        assert_eq!(
            app.snapshot().projects[0].workspaces[0].source,
            Some(source)
        );
        app.handle(Event::CheckResult {
            tree: "main".into(),
            operation: CheckOperation::Request,
            prepared: true,
            result: Err("Docker daemon unavailable".into()),
        })
        .unwrap();
        assert_eq!(app.snapshot().projects[0].workspaces[0].source, None);
    }

    #[test]
    fn scrollbar_click_and_drag_reach_history_and_live_output() {
        use crossterm::event::MouseEvent;
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = Session::spawn(
            1,
            "shell",
            None,
            directory.path(),
            &directory.path().join("unused.sock"),
            app.tx.clone(),
            12,
            38,
            Some((
                "/bin/sh".into(),
                vec!["-c".into(), "IFS= read -r line".into()],
            )),
            false,
            None,
        )
        .unwrap();
        {
            let mut parser = session.parser.lock();
            for row in 0..60 {
                parser.process(format!("row-{row:02}\r\n").as_bytes());
            }
        }
        app.project.workspaces[0].sessions.push(session);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(40, 14)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let bar = app.panes[0].scrollbar.unwrap();
        assert_eq!(app.panes[0].body.bottom(), 14);
        assert_eq!(bar.thumb.bottom(), bar.track.bottom());
        let mouse = |kind, column, row| {
            Event::Input(crossterm::event::Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }))
        };
        app.handle(mouse(
            MouseEventKind::Down(MouseButton::Left),
            bar.track.x,
            bar.track.y,
        ))
        .unwrap();
        assert!(
            app.focused_session()
                .unwrap()
                .parser
                .lock()
                .screen()
                .contents()
                .starts_with("row-00")
        );
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        // A drag remains captured even after the pointer leaves the narrow gutter.
        app.handle(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            bar.track.bottom() - 1,
        ))
        .unwrap();
        app.handle(mouse(
            MouseEventKind::Up(MouseButton::Left),
            0,
            bar.track.bottom() - 1,
        ))
        .unwrap();
        let parser = app.focused_session().unwrap().parser.lock();
        assert_eq!(parser.screen().scrollback(), 0);
        assert!(parser.screen().contents().contains("row-59"));
        drop(parser);
        assert!(app.scroll_drag.is_none());
    }

    #[test]
    fn queued_mouse_and_output_cannot_use_a_closed_split_pane() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let (mut app, _queued, _events) = interaction_app();
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary = Some(1);
        app.project.focus_secondary = true;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let old_body = app.panes[1].body;
        app.close_workspace();
        app.handle(Event::Input(crossterm::event::Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: old_body.x,
            row: old_body.y,
            modifiers: KeyModifiers::NONE,
        })))
        .unwrap();
        assert!(!app.handle(Event::Dirty(99)).unwrap());
        assert_eq!(app.focused().tree.id, "main");
        assert_eq!(app.project.workspaces.len(), 1);
        assert!(!app.project.focus_secondary);
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        assert_eq!(app.panes.len(), 1);
        assert_eq!(app.panes[0].workspace, 0);
    }

    #[test]
    fn closing_last_workspace_forgets_it_but_quit_preserves_open_tabs() {
        let (mut app, _queued, _events) = interaction_app();
        app.project.active = 1;
        app.action(Action::Quit).unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .unwrap();
        let saved = app.snapshot();
        assert_eq!(saved.projects[0].workspaces.len(), 2);
        assert_eq!(saved.projects[0].active, 1);
        app.should_quit = false;
        app.close_workspace();
        assert_eq!(
            app.snapshot().projects[0].workspaces[0].path,
            PathBuf::from("/interaction-fixture/main")
        );
        app.close_workspace();
        assert!(app.should_quit);
        assert!(app.snapshot().projects.is_empty());
    }

    /// The exit of session `session` as its wait thread reports it, long after its start.
    fn exited(session: u64, success: bool) -> Event {
        let code = if success {
            "Success"
        } else {
            "Exited with code 1"
        };
        Event::Exited {
            session,
            code: code.into(),
            success,
            ran: Duration::from_secs(5),
        }
    }

    #[test]
    fn ctrl_d_goes_to_the_agent() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let output = directory.path().join("received");
        let mut session = recording_session(1, directory.path(), app.tx.clone(), &output);
        session.kind = "omp".into();
        app.project.workspaces[0].sessions.push(session);
        app.handle(Event::Input(crossterm::event::Event::Key(KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        ))))
        .unwrap();
        wait_for_file(&output, b"\x04");
        assert!(app.modal.is_none());
        assert_eq!(app.focused().sessions.len(), 1);
        assert_eq!(app.focused_session().unwrap().id, 1);
    }

    #[test]
    fn exited_split_pane_leaves_the_other_full_width_and_focused() {
        let directory = tempfile::tempdir().unwrap();
        // Two sessions of one workspace side by side, the second one focused; either can end.
        for (ended, survivor) in [(2, 1), (1, 2)] {
            let (mut app, _queued, _events) = interaction_app();
            for id in 1..=2 {
                let session = sleeping_session(&app, directory.path(), id);
                app.project.workspaces[0].sessions.push(session);
            }
            app.project.layout = LayoutMode::Vertical;
            app.project.secondary = Some(0);
            app.project.secondary_session = Some(1);
            app.project.focus_secondary = true;
            app.handle(exited(ended, true)).unwrap();
            assert!(app.project.layout == LayoutMode::Full);
            assert_eq!(app.project.secondary, None);
            assert_eq!(app.project.secondary_session, None);
            assert_eq!(app.focused().sessions.len(), 1);
            assert_eq!(app.focused_session().unwrap().id, survivor);
            // A session closing inside a tab has nothing to say.
        }

        // Two workspaces side by side: the focused one's only session ends, and its tab closes.
        let (mut app, _queued, _events) = interaction_app();
        for (workspace, id) in [(0, 1), (1, 2)] {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[workspace].sessions.push(session);
        }
        app.project.layout = LayoutMode::Horizontal;
        app.project.secondary = Some(1);
        app.project.focus_secondary = true;
        app.handle(exited(2, true)).unwrap();
        assert!(app.project.layout == LayoutMode::Full);
        assert_eq!(app.project.secondary, None);
        assert_eq!(app.project.workspaces.len(), 1);
        assert_eq!(app.focused().tree.id, "main");
        assert_eq!(app.focused_session().unwrap().id, 1);

        assert!(!app.should_quit);
    }

    #[test]
    fn exited_session_gives_way_to_its_neighbour() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        for id in 1..=4 {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[0].sessions.push(session);
        }
        let ids = |app: &App| -> Vec<u64> { app.focused().sessions.iter().map(|s| s.id).collect() };
        // The selected session gives way to the next one.
        app.project.workspaces[0].selected = 1;
        app.handle(exited(2, true)).unwrap();
        assert_eq!(ids(&app), [1, 3, 4]);
        assert_eq!(app.focused_session().unwrap().id, 3);
        // One that is not shown leaves the selection on its session.
        app.handle(exited(1, false)).unwrap();
        assert_eq!(ids(&app), [3, 4]);
        assert_eq!(app.focused_session().unwrap().id, 3);
        // The last one gives way to the one before it.
        app.project.workspaces[0].selected = 1;
        app.handle(exited(4, true)).unwrap();
        assert_eq!(ids(&app), [3]);
        assert_eq!(app.focused_session().unwrap().id, 3);

        assert!(app.state_dirty);
    }

    #[test]
    fn exited_last_session_closes_its_tab_and_the_last_tab_ends_crit() {
        let directory = tempfile::tempdir().unwrap();
        let start = || {
            let (mut app, queued, events) = interaction_app();
            for (workspace, id) in [(0, 1), (1, 2)] {
                let session = sleeping_session(&app, directory.path(), id);
                app.project.workspaces[workspace].sessions.push(session);
            }
            (app, queued, events)
        };
        // A tab in the background closes without moving the focus.
        let (mut app, _queued, _events) = start();
        app.handle(exited(2, true)).unwrap();
        assert_eq!(app.project.workspaces.len(), 1);
        assert_eq!(app.focused_session().unwrap().id, 1);

        let (mut app, _queued, _events) = start();
        // An agent that quits closes like a shell that ends.
        app.project.workspaces[1].sessions[0].kind = "omp".into();
        app.handle(exited(1, true)).unwrap();
        assert_eq!(app.project.workspaces.len(), 1);
        assert_eq!(app.focused().tree.id, "other");
        assert_eq!(app.focused_session().unwrap().id, 2);

        assert!(!app.should_quit);
        app.handle(exited(2, true)).unwrap();
        assert!(app.should_quit);
        // As Kitty after its last window: the next launch starts at the chooser.
        assert!(app.snapshot().projects.is_empty());
    }

    #[test]
    fn failed_agent_stays_with_its_exit_status() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let mut session = sleeping_session(&app, directory.path(), 1);
        session.kind = "opencode".into();
        app.project.workspaces[0].sessions.push(session);
        app.handle(exited(1, false)).unwrap();
        let session = app.focused_session().unwrap();
        assert_eq!(session.id, 1);
        assert_eq!(session.state, AgentState::Exited);
        assert_eq!(session.message.as_deref(), Some("Exited with code 1"));
        assert_eq!(app.project.workspaces.len(), 2);

        assert!(!app.should_quit);
    }

    #[test]
    fn agent_that_quits_as_it_starts_stays_but_a_shell_closes() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        app.project.workspaces.truncate(1);
        for id in 1..=2 {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[0].sessions.push(session);
        }
        app.project.workspaces[0].sessions[0].kind = "omp".into();
        let at_once = |session| Event::Exited {
            session,
            code: "Success".into(),
            success: true,
            ran: App::AGENT_STARTUP - Duration::from_millis(1),
        };
        app.handle(at_once(2)).unwrap();
        assert_eq!(app.focused().sessions.len(), 1);
        // The last pane, which would take Crit with it.
        app.handle(at_once(1)).unwrap();
        assert!(!app.should_quit);
        let session = app.focused_session().unwrap();
        assert_eq!(session.state, AgentState::Exited);
        assert_eq!(session.message.as_deref(), Some("Success"));
    }

    #[test]
    fn project_switcher_tracks_highlight_across_background_project_closures() {
        let (mut app, _queued, _events) = interaction_app();
        for name in ["first", "second", "third", "fourth"] {
            let (mut saved, _, _) = interaction_app();
            saved.project.name = name.into();
            saved.project.workspaces.truncate(1);
            app.saved_projects.push(saved.project);
        }
        app.modal = Some(Modal::SwitchProject { selected: 2 });
        let highlighted = |app: &App| match app.modal {
            Some(Modal::SwitchProject { selected }) => app.saved_projects[selected].name.clone(),
            _ => panic!("expected switch project dialog"),
        };
        app.close_tab(Some(0), 0);
        assert_eq!(highlighted(&app), "third");
        app.close_tab(Some(1), 0);
        assert_eq!(highlighted(&app), "fourth");
        app.close_tab(Some(1), 0);
        assert_eq!(highlighted(&app), "second");
        app.close_tab(Some(0), 0);
        assert!(app.modal.is_none());
    }

    #[test]
    fn exits_in_background_projects_close_there() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(session);
        let (mut background, _, _) = interaction_app();
        background.project.name = "background".into();
        background.project.order = 1;
        // Its first tab has sessions 2 and 3, with 3 selected; its second tab has 4 alone.
        for (workspace, id) in [(0, 2), (0, 3), (1, 4)] {
            let session = sleeping_session(&app, directory.path(), id);
            background.project.workspaces[workspace]
                .sessions
                .push(session);
        }
        background.project.workspaces[0].selected = 1;
        app.saved_projects.push(background.project);
        // A hidden session goes, and its tab keeps its selected session.
        app.handle(exited(2, true)).unwrap();
        let saved = &app.saved_projects[0].workspaces[0];
        assert_eq!(saved.sessions.len(), 1);
        assert_eq!(saved.sessions[0].id, 3);
        assert_eq!(saved.selected, 0);

        // A background tab left without sessions closes, and the current project stays put.
        app.handle(exited(4, true)).unwrap();
        assert_eq!(app.saved_projects[0].workspaces.len(), 1);

        assert_eq!(app.project.workspaces.len(), 2);
        assert_eq!(app.focused_session().unwrap().id, 1);
        // So does a background project left without tabs.
        app.alert = None;
        app.handle(exited(3, true)).unwrap();
        assert!(app.saved_projects.is_empty());

        assert_eq!(app.focused_session().unwrap().id, 1);

        // The current project, left without tabs, gives way to the other one.
        let (mut app, _queued, _events) = interaction_app();
        app.project.workspaces.truncate(1);
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(session);
        let (mut background, _, _) = interaction_app();
        background.project.name = "background".into();
        background.project.order = 1;
        let session = sleeping_session(&app, directory.path(), 2);
        background.project.workspaces[0].sessions.push(session);
        app.saved_projects.push(background.project);
        app.handle(exited(1, true)).unwrap();
        assert!(!app.should_quit);
        assert_eq!(app.project.name, "background");
        assert!(app.saved_projects.is_empty());
        assert_eq!(app.focused_session().unwrap().id, 2);
    }

    #[test]
    fn a_confirmation_about_the_focus_goes_when_its_subject_closes() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        for (workspace, id) in [(0, 1), (0, 2), (0, 3), (1, 4), (1, 5)] {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[workspace].sessions.push(session);
        }
        let asks = |app: &App, close_tab: bool| match &app.modal {
            Some(Modal::Confirm(Confirm::CloseWorktree { .. })) => close_tab,
            Some(Modal::Confirm(Confirm::CloseSession)) => !close_tab,
            _ => false,
        };
        // The focused session goes: Close session would end the next one.
        app.modal = Some(Modal::Confirm(Confirm::CloseSession));
        app.handle(exited(1, true)).unwrap();
        assert!(app.modal.is_none());
        // A top tab now identifies a session even while its workspace keeps a sibling.
        app.modal = Some(Modal::Confirm(Confirm::CloseWorktree { selected: 2 }));
        app.handle(exited(2, true)).unwrap();
        assert!(app.modal.is_none());
        // A session of another tab goes: the focused session is still the one to close.
        app.modal = Some(Modal::Confirm(Confirm::CloseSession));
        app.handle(exited(4, true)).unwrap();
        assert!(asks(&app, false));
        // The focused session goes with its tab: Close tab would close the next one.
        app.modal = Some(Modal::Confirm(Confirm::CloseWorktree { selected: 2 }));
        app.handle(exited(3, true)).unwrap();
        assert!(app.modal.is_none());
        assert_eq!(app.focused_session().unwrap().id, 5);
    }

    #[test]
    fn close_tab_only_closes_its_instance_and_keeps_the_sibling_pty() {
        let directory = tempfile::tempdir().unwrap();
        for split in [false, true] {
            let (mut app, _queued, _events) = interaction_app();
            app.project.workspaces.truncate(1);
            for id in 1..=2 {
                let session = sleeping_session(&app, directory.path(), id);
                app.project.workspaces[0].sessions.push(session);
            }
            let survivor = &app.project.workspaces[0].sessions[0];
            let pid = survivor.pid();
            let parser = survivor.parser.clone();
            parser.lock().process(b"preserved sibling output");
            if split {
                app.project.layout = LayoutMode::Vertical;
                app.project.secondary = Some(0);
                app.project.secondary_session = Some(1);
                app.project.focus_secondary = true;
            } else {
                app.project.workspaces[0].selected = 1;
            }
            app.action(Action::CloseWorktree).unwrap();
            app.modal_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE))
                .unwrap();
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            assert!(!app.should_quit);
            assert!(app.modal.is_none());
            assert_eq!(app.project.workspaces.len(), 1);
            assert_eq!(app.focused().sessions.len(), 1);
            let survivor = app.focused_session().unwrap();
            assert_eq!(survivor.id, 1);
            assert_eq!(survivor.pid(), pid);
            assert!(Arc::ptr_eq(&survivor.parser, &parser));
            assert!(survivor.alive.load(Ordering::Acquire));
            assert!(
                parser
                    .lock()
                    .screen()
                    .contents()
                    .contains("preserved sibling output")
            );
        }
    }

    #[test]
    fn ctrl_shift_w_on_the_last_session_closes_its_tab() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        for (workspace, id) in [(0, 1), (1, 2)] {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[workspace].sessions.push(session);
        }
        app.action(Action::CloseSession).unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.modal.is_none());
        assert_eq!(app.project.workspaces.len(), 1);
        assert_eq!(app.focused_session().unwrap().id, 2);

        app.action(Action::CloseSession).unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.should_quit);
    }

    #[test]
    fn open_intent_tolerates_non_utf8_paths() {
        use std::os::unix::ffi::OsStringExt;
        let (mut app, _queued, _events) = interaction_app();
        let bad = |path: &[u8]| PathBuf::from(std::ffi::OsString::from_vec(path.to_vec()));
        app.project.repository = Some(worktree::Repository {
            root: bad(b"/interaction-fixture/bad-\xff"),
            common_dir: bad(b"/interaction-fixture/bad-\xff/.git"),
        });
        app.project.workspaces[0].tree.path = bad(b"/interaction-fixture/bad-\xff");
        app.open_intent().unwrap();
        let Some(Modal::Intent(dialog)) = &app.modal else {
            panic!("expected interpreter dialog");
        };
        for path in [
            &dialog.context["active_project"]["path"],
            &dialog.context["active_project"]["common_dir"],
            &dialog.context["focused_worktree"]["path"],
        ] {
            assert!(path.is_string());
        }
    }

    #[test]
    fn input_forwarded_to_a_pane_draws_no_frame_of_its_own() {
        // The program draws its answer, if any, through its own output.
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(session);
        for native_keys in [false, true] {
            app.native_keys = native_keys;
            assert!(!app.handle(key_event(KeyCode::Char('a'))).unwrap());
            assert!(
                !app.handle(Event::Input(crossterm::event::Event::Paste("a".into())))
                    .unwrap()
            );
        }
    }

    #[test]
    fn errors_do_not_resize_panes_or_steal_async_dialog_results() {
        let directory = tempfile::tempdir().unwrap();
        for native in [false, true] {
            let (mut app, _queued, _events) = interaction_app();
            let output = directory.path().join(format!("received-{native}"));
            let session = recording_session(1, directory.path(), app.tx.clone(), &output);
            let parser = session.parser.clone();
            app.project.workspaces[0].sessions.push(session);
            let size = ratatui::layout::Size::new(80, 24);
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            ui::resize_sessions(&mut app, size).unwrap();
            let before = parser.lock().screen().contents();
            app.native_keys = native;
            app.modal = Some(Modal::Loading {
                request: 42,
                message: "Reading worktrees...",
                retry: None,
            });
            app.handle(Event::Error("a background operation failed".into()))
                .unwrap();
            for event in [
                key_event(KeyCode::Char('x')),
                Event::Input(crossterm::event::Event::Paste("blocked".into())),
                mouse_event(MouseEventKind::Down(MouseButton::Left), 2, 4),
            ] {
                assert!(!app.handle(event).unwrap());
            }
            let tree = app.project.workspaces[1].tree.clone();
            app.handle(Event::Worktrees {
                request: 42,
                project: PathBuf::from("/interaction-fixture/.git"),
                result: Ok(vec![tree]),
                agent: None,
            })
            .unwrap();
            assert!(app.alert.is_some());
            assert!(matches!(
                &app.modal,
                Some(Modal::OpenWorktree { selected: 0, .. })
            ));
            ui::resize_sessions(&mut app, size).unwrap();
            terminal
                .draw(|frame| {
                    ui::draw(frame, &mut app);
                })
                .unwrap();
            assert_eq!(parser.lock().screen().size(), (22, 76));
            assert_eq!(parser.lock().screen().contents(), before);
            assert_eq!(app.panes[0].body.bottom(), 24);
            app.handle(key_event(KeyCode::Enter)).unwrap();
            assert!(app.alert.is_none());
            // Enter acknowledges the error only; it must not select a worktree behind it.
            assert!(matches!(
                &app.modal,
                Some(Modal::OpenWorktree { selected: 0, .. })
            ));
            assert_eq!(app.focused().tree.id, "main");
            app.modal = None;
            app.handle(Event::Input(crossterm::event::Event::Paste(
                "resumed".into(),
            )))
            .unwrap();
            wait_for_file(&output, b"resumed");
        }
    }

    #[test]
    fn invisible_errors_require_escape_not_an_unseen_confirmation() {
        let (mut app, _queued, _events) = interaction_app();
        app.interaction_visible = false;
        app.show_error("could not save the workspace");
        assert!(!app.handle(key_event(KeyCode::Enter)).unwrap());
        assert!(app.alert.is_some());
        app.handle(key_event(KeyCode::Esc)).unwrap();
        assert!(app.alert.is_none());
    }

    #[test]
    fn failed_checkpoint_disables_saving_and_reports_the_failure() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state");
        let mut store = Some(restore::Store::open_in(&path).unwrap());
        let (mut app, _queued, _events) = interaction_app();
        std::fs::remove_dir_all(&path).unwrap();
        app.state_dirty = true;
        assert!(app.checkpoint(&mut store));
        assert!(store.is_none());
        assert!(app.alert.is_some());
        app.handle(key_event(KeyCode::Enter)).unwrap();
        app.state_dirty = true;
        assert!(!app.checkpoint(&mut store));
        assert!(!path.exists());
    }

    #[test]
    fn input_forwarded_to_a_scrolled_back_pane_redraws_it_live() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        session
            .parser
            .lock()
            .process("line\r\n".repeat(30).as_bytes());
        app.project.workspaces[0].sessions.push(session);
        let scrollback = |app: &App| {
            app.project.workspaces[0].sessions[0]
                .parser
                .lock()
                .screen()
                .scrollback()
        };
        for native_keys in [false, true] {
            app.native_keys = native_keys;
            for event in [
                key_event(KeyCode::Char('a')),
                Event::Input(crossterm::event::Event::Paste("a".into())),
            ] {
                app.project.workspaces[0].sessions[0].scroll_to(5);
                assert_eq!(scrollback(&app), 5);
                assert!(app.handle(event).unwrap());
                assert_eq!(scrollback(&app), 0);
            }
        }
    }

    #[test]
    fn input_forwarded_to_a_pane_redraws_to_clear_the_selection() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(session);
        for native_keys in [false, true] {
            app.native_keys = native_keys;
            for event in [
                key_event(KeyCode::Char('a')),
                Event::Input(crossterm::event::Event::Paste("a".into())),
            ] {
                let selection = Selection::new(
                    1,
                    Rect::new(0, 1, 40, 10),
                    app.project.workspaces[0].sessions[0].parser.lock().screen(),
                    0,
                    1,
                );
                app.selection = Some(selection);
                assert!(app.handle(event).unwrap());
                assert!(app.selection.is_none());
            }
        }
    }

    #[test]
    fn focus_reports_stay_with_crit_and_leave_the_screen_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        let parser = session.parser.clone();
        // History to scroll back through.
        parser.lock().process("line\r\n".repeat(30).as_bytes());
        app.project.workspaces[0].sessions.push(session);
        let body = Rect::new(0, 1, 40, 10);
        for native_keys in [false, true] {
            for alert in [false, true] {
                // Below the minimum size, as behind an alert, other input is held back.
                for visible in [true, false] {
                    app.native_keys = native_keys;
                    app.interaction_visible = visible;
                    if alert {
                        app.show_error("still here");
                    }
                    let mut selection = Selection::new(1, body, parser.lock().screen(), 0, 1);
                    selection.update(1, 1);
                    app.selection = Some(selection);
                    app.scroll_drag = Some((1, 0));
                    app.split_drag = Some(SplitDrag {
                        cut: crate::tiles::Cut {
                            axis: crate::tiles::Axis::Columns,
                            tracks: 2,
                            edge: 1,
                        },
                        offset: 0,
                    });
                    app.mouse_capture = Some(MouseCapture {
                        session: 1,
                        body,
                        last: MouseEvent {
                            kind: MouseEventKind::Down(MouseButton::Left),
                            column: 0,
                            row: 1,
                            modifiers: KeyModifiers::NONE,
                        },
                    });
                    app.project.workspaces[0].sessions[0].scroll_to(5);
                    // Losing focus repaints the window; regaining it
                    // draws at once.
                    assert!(app.handle(focus_event(false)).unwrap());
                    assert!(!app.window_focused);
                    assert!(app.handle(focus_event(true)).unwrap());
                    assert!(app.window_focused);
                    assert_eq!(app.alert.is_some(), alert);
                    assert!(app.selection.as_ref().is_some_and(|s| !s.dragging));
                    assert!(app.scroll_drag.is_none() && app.split_drag.is_none());
                    assert!(app.mouse_capture.is_none());
                    assert_eq!(parser.lock().screen().scrollback(), 5);
                    app.alert = None;
                }
            }
        }
        // None of it reached the program: its terminal echoes what it is sent, and the first
        // thing it echoes is a key typed after the focus changes.
        app.native_keys = false;
        app.interaction_visible = true;
        app.handle(key_event(KeyCode::Char('x'))).unwrap();
        let echoed = || parser.lock().screen().rows(0, 40).last().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while echoed().is_empty() {
            assert!(Instant::now() < deadline, "the key was never echoed");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(echoed(), "x");
    }

    #[test]
    fn restore_leaves_out_missing_items_and_keeps_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("kept");
        let gone = directory.path().join("gone");
        std::fs::create_dir(&kept).unwrap();
        std::fs::create_dir(&gone).unwrap();
        let saved = |path: &Path, kinds: &[&str], split: bool| restore::SavedProject {
            label: None,
            terminal_only: false,
            workspaces: vec![restore::SavedWorkspace {
                label: None,
                path: path.to_path_buf(),
                source: None,
                sessions: kinds
                    .iter()
                    .map(|kind| restore::SavedSession {
                        job: None,
                        label: None,
                        cwd: None,
                        kind: (*kind).into(),
                        resume: None,
                    })
                    .collect(),
                selected: 0,
                terminal_splits: Vec::new(),
            }],
            active: 0,
            secondary: split.then_some(0),
            secondary_session: split.then_some(1),
            tiled: false,
            focus_secondary: split,
            layout: if split {
                restore::SavedLayout::Vertical
            } else {
                restore::SavedLayout::Full
            },
            split_ratio: restore::default_split_ratio(),
            height_ratio: restore::default_split_ratio(),
            grid_sizes: Default::default(),
        };
        let snapshot = |projects, active_project| restore::Snapshot {
            version: restore::VERSION,
            projects,
            active_project,
            native_keys: false,
            overview_sidebar: false,
            overview_sizes: Default::default(),
            resource_width: None,
            background_agents: true,
            legacy_cpu_percent: Default::default(),
        };
        // The shared split's second chat cannot start, and the current project is deleted.
        let both = snapshot(
            vec![
                saved(&kept, &["shell", "bogus", "codex"], true),
                saved(&gone, &["shell"], false),
            ],
            1,
        );
        std::fs::remove_dir(&gone).unwrap();
        let (tx, _events) = mpsc::sync_channel(64);
        let socket = directory.path().join("unused.sock");
        let size = ratatui::layout::Size::new(80, 24);
        let background_agents = false;
        let sandbox = Sandbox::at(&directory.path().join("sandbox"), false);
        std::fs::create_dir(sandbox.root()).unwrap();
        let mut next_session = 1;
        let (restored, skipped) = restore_projects(
            &both,
            None,
            &Settings::default(),
            &socket,
            background_agents,
            Some(&sandbox),
            &tx,
            size,
            &mut next_session,
            &mut LinkIds::new(),
        );
        let (current, others) = restored.expect("the surviving project reopens");
        assert_eq!(current.name, "kept");
        assert!(others.is_empty());
        assert_eq!(current.workspaces[0].sessions.len(), 1);
        assert!(current.layout == LayoutMode::Full);
        assert_eq!(
            (
                current.secondary,
                current.secondary_session,
                current.focus_secondary
            ),
            (None, None, false)
        );
        assert_eq!(skipped.len(), 3, "{skipped:?}");
        assert!(
            skipped
                .iter()
                .any(|line| line.contains("codex session") && line.contains("disabled"))
        );
        assert!(skipped.iter().any(|line| line.contains("bogus session in")));
        assert!(
            skipped
                .iter()
                .any(|line| line.contains(gone.to_str().unwrap()))
        );
        // The pane that reopened keeps its scratch in its workspace's directory.
        let made: Vec<PathBuf> = std::fs::read_dir(sandbox.root())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(made, [sandbox.workspace(&kept).unwrap().dir]);

        // What is left is a state that can be saved again.
        let (mut app, _queued, _app_events) = interaction_app();
        app.project = current;
        app.saved_projects = others;
        restore::Store::open_in(directory.path().join("state"))
            .unwrap()
            .save(&app.snapshot())
            .unwrap();

        // With every project gone nothing reopens, and no session id is used up.
        let before = next_session;
        let only_gone = snapshot(vec![saved(&gone, &["shell"], false)], 0);
        let (restored, skipped) = restore_projects(
            &only_gone,
            None,
            &Settings::default(),
            &socket,
            background_agents,
            None,
            &tx,
            size,
            &mut next_session,
            &mut LinkIds::new(),
        );
        assert!(restored.is_none());
        assert_eq!(skipped.len(), 1);
        assert_eq!(next_session, before);
    }

    #[test]
    fn opencode_restore_validates_exact_saved_identities() {
        let session = |resume: Option<&str>| restore::SavedSession {
            job: None,
            label: None,
            cwd: None,
            kind: "opencode".into(),
            resume: resume.map(str::to_owned),
        };
        let mut chats = integration::OpencodeChats::default();
        chats.existing.insert("ses_saved".into());
        chats.latest.insert("/w/a".into(), "ses_newest".into());
        let chats = Ok(chats);
        assert!(check_resume(&session(Some("ses_saved")), &chats).is_ok());
        assert!(check_resume(&session(Some("ses_newest")), &chats).is_err());
        assert!(check_resume(&session(Some("")), &chats).is_err());
        let missing = check_resume(&session(Some("ses_gone")), &chats).unwrap_err();
        assert_eq!(
            missing.to_string(),
            "saved OpenCode chat does not exist: ses_gone"
        );
        let unavailable = Err("OpenCode server unavailable".into());
        assert_eq!(
            check_resume(&session(Some("ses_saved")), &unavailable)
                .unwrap_err()
                .to_string(),
            "OpenCode server unavailable"
        );
        // A pane with no remembered identity starts fresh if discovery has no answer.
        assert!(check_resume(&session(None), &chats).is_ok());
        assert!(check_resume(&session(None), &unavailable).is_ok());
    }

    #[test]
    fn opencode_restore_passes_the_exact_folder_chat_and_never_continue() {
        let directory = tempfile::tempdir().unwrap();
        let physical = directory.path().canonicalize().unwrap().join("workspace");
        std::fs::create_dir(&physical).unwrap();
        let alias = directory.path().join("saved-workspace");
        std::os::unix::fs::symlink(&physical, &alias).unwrap();
        let saved = restore::SavedProject {
            label: None,
            terminal_only: false,
            workspaces: vec![restore::SavedWorkspace {
                label: None,
                path: alias,
                source: None,
                sessions: vec![
                    restore::SavedSession {
                        job: None,
                        label: None,
                        cwd: None,
                        kind: "opencode".into(),
                        resume: Some("ses_saved".into()),
                    },
                    restore::SavedSession {
                        job: None,
                        label: None,
                        cwd: None,
                        kind: "opencode".into(),
                        resume: None,
                    },
                    restore::SavedSession {
                        job: None,
                        label: None,
                        cwd: None,
                        kind: "opencode".into(),
                        resume: Some("ses_gone".into()),
                    },
                ],
                selected: 0,
                terminal_splits: Vec::new(),
            }],
            active: 0,
            secondary: None,
            secondary_session: None,
            tiled: false,
            focus_secondary: false,
            layout: restore::SavedLayout::Full,
            split_ratio: restore::default_split_ratio(),
            height_ratio: restore::default_split_ratio(),
            grid_sizes: Default::default(),
        };
        for (mut discovery, expected) in [
            (
                Ok(integration::OpencodeChats {
                    existing: ["ses_saved".into()].into_iter().collect(),
                    latest: [(physical.to_str().unwrap().into(), "ses_newest".into())]
                        .into_iter()
                        .collect(),
                }),
                vec![Some("ses_saved"), Some("ses_newest")],
            ),
            (Ok(integration::OpencodeChats::default()), vec![None]),
            (Err("OpenCode server unavailable".into()), vec![None]),
        ] {
            let mut resumed = Vec::new();
            let mut skipped = Vec::new();
            restore_project(
                &saved,
                None,
                &Settings::default(),
                &mut discovery,
                &mut |kind, resume, cwd| {
                    assert_eq!(kind, "opencode");
                    assert_eq!(cwd, physical);
                    resumed.push(match resume {
                        Some(integration::Resume::Chat(identity)) => Some(identity.to_owned()),
                        None => None,
                        Some(
                            integration::Resume::Continue | integration::Resume::Interrupted(_),
                        ) => {
                            panic!("a workspace restore must only reopen the exact chat")
                        }
                    });
                    anyhow::bail!("recorded spawn")
                },
                &mut skipped,
                &mut LinkIds::new(),
            )
            .unwrap();
            assert_eq!(
                resumed,
                expected
                    .into_iter()
                    .map(|id| id.map(str::to_owned))
                    .collect::<Vec<_>>()
            );
            assert_eq!(skipped.len(), 3);
        }
    }

    #[test]
    fn restored_fallback_chat_is_claimed_once_and_only_after_a_successful_spawn() {
        let directory = tempfile::tempdir().unwrap();
        let saved = restore::SavedProject {
            label: None,
            terminal_only: false,
            workspaces: vec![restore::SavedWorkspace {
                label: None,
                path: directory.path().to_path_buf(),
                source: None,
                sessions: vec![restore::SavedSession {
                    job: None,
                    label: None,
                    cwd: None,
                    kind: "opencode".into(),
                    resume: None,
                }],
                selected: 0,
                terminal_splits: Vec::new(),
            }],
            active: 0,
            secondary: None,
            secondary_session: None,
            tiled: false,
            focus_secondary: false,
            layout: restore::SavedLayout::Full,
            split_ratio: restore::default_split_ratio(),
            height_ratio: restore::default_split_ratio(),
            grid_sizes: Default::default(),
        };
        let mut chats = Ok(integration::OpencodeChats {
            existing: Default::default(),
            latest: [(
                directory.path().to_str().unwrap().into(),
                "ses_newest".into(),
            )]
            .into_iter()
            .collect(),
        });
        let (tx, _events) = mpsc::sync_channel(32);
        let mut resumed = Vec::new();
        let mut skipped = Vec::new();
        for fail in [true, false, false] {
            let project = restore_project(
                &saved,
                None,
                &Settings::default(),
                &mut chats,
                &mut |_, resume, cwd| {
                    resumed.push(match resume {
                        Some(integration::Resume::Chat(identity)) => Some(identity.to_owned()),
                        None => None,
                        _ => unreachable!(),
                    });
                    if fail {
                        anyhow::bail!("launch failed");
                    }
                    Session::spawn(
                        1,
                        "shell",
                        None,
                        cwd,
                        &directory.path().join("socket"),
                        tx.clone(),
                        10,
                        40,
                        Some(("/bin/sh".into(), vec!["-c".into(), "exit 0".into()])),
                        false,
                        None,
                    )
                },
                &mut skipped,
                &mut LinkIds::new(),
            )
            .unwrap();
            assert_eq!(project.workspaces[0].sessions.len(), usize::from(!fail));
        }
        assert_eq!(
            resumed,
            [Some("ses_newest".into()), Some("ses_newest".into()), None]
        );
        assert_eq!(skipped.len(), 1);
    }

    /// The child half of `panic_message_survives_leaving_the_alternate_screen`. It holds the
    /// terminal as Crit does, then panics on its thread, and does nothing unless asked to.
    #[test]
    fn panic_child_holding_the_terminal() {
        if std::env::var_os("CRIT_TEST_PANIC_CHILD").is_none() {
            return;
        }
        let _guard = TerminalGuard::enter(OuterKeys::None).unwrap();
        install_panic_hook(OuterKeys::None);
        print!("ui-frame\r\n");
        io::stdout().flush().unwrap();
        panic!("PANIC-MARKER on the UI thread");
    }

    #[test]
    fn panic_message_survives_leaving_the_alternate_screen() {
        let (tx, events) = mpsc::sync_channel(4096);
        let session = Session::spawn(
            1,
            "shell",
            None,
            Path::new("/"),
            Path::new("/unused.sock"),
            tx,
            30,
            120,
            Some((
                "/usr/bin/env".into(),
                vec![
                    "CRIT_TEST_PANIC_CHILD=1".into(),
                    std::env::current_exe().unwrap().display().to_string(),
                    "--exact".into(),
                    "app::tests::panic_child_holding_the_terminal".into(),
                    "--nocapture".into(),
                    "--test-threads=1".into(),
                ],
            )),
            false,
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Event::Exited { .. }) => break,
                Ok(_) => {}
                Err(_) => panic!("the child did not exit"),
            }
        }
        // The message is printed after the terminal is restored, so once it is on the screen
        // it is on the normal one. A lost message never arrives.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !session
            .parser
            .lock()
            .screen()
            .contents()
            .contains("PANIC-MARKER")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let parser = session.parser.lock();
        let screen = parser.screen();
        assert!(
            screen.contents().contains("PANIC-MARKER"),
            "the panic message was discarded with the alternate screen: {:?}",
            screen.contents()
        );
        assert!(!screen.alternate_screen());
    }

    #[test]
    fn non_utf8_projects_are_left_out_of_the_snapshot() {
        use std::os::unix::ffi::OsStringExt;
        let non_utf8 = || PathBuf::from(std::ffi::OsString::from_vec(b"/x/caf\xe9".to_vec()));
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let mut odd = Project::terminal(directory.path()).unwrap();
        odd.workspaces[0].tree.path = non_utf8();
        odd.order = 1;
        app.saved_projects.push(odd);
        app.project.workspaces[0].source = Some(non_utf8());
        let snapshot = app.snapshot();
        assert_eq!(snapshot.projects.len(), 1);
        assert_eq!(snapshot.projects[0].workspaces[0].source, None);
        // Saving would otherwise fail on the path and switch saving off for the window.
        restore::Store::open_in(directory.path().join("state"))
            .unwrap()
            .save(&snapshot)
            .unwrap();
    }

    #[test]
    fn tiny_terminal_keeps_last_usable_pty_size() {
        use ratatui::layout::Size;
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        let parser = session.parser.clone();
        app.project.workspaces[0].sessions.push(session);
        ui::resize_sessions(&mut app, Size::new(80, 24)).unwrap();
        assert_eq!(parser.lock().screen().size(), (22, 76));
        // Nothing is drawn below 30x10, so the program keeps its last usable size.
        for tiny in [
            Size::new(3, 10),
            Size::new(40, 4),
            Size::new(29, 10),
            Size::new(30, 9),
        ] {
            ui::resize_sessions(&mut app, tiny).unwrap();
            assert_eq!(parser.lock().screen().size(), (22, 76));
        }
        ui::resize_sessions(&mut app, Size::new(30, 10)).unwrap();
        assert_eq!(parser.lock().screen().size(), (9, 30));
    }

    #[test]
    fn clicking_the_focused_pane_does_not_mark_state_dirty() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(session);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        app.state_dirty = false;
        let body = app.panes[0].body;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle(mouse_event(kind, body.x + 1, body.y + 1))
                .unwrap();
        }
        assert!(!app.state_dirty, "an unchanged focus has nothing to save");

        // Clicking the other pane really moves focus, and that is saved.
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary = Some(1);
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let other = app.panes[1].body;
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            other.x + 1,
            other.y + 1,
        ))
        .unwrap();
        assert!(app.project.focus_secondary);
        assert!(app.state_dirty);
    }

    #[test]
    fn unchanged_state_is_not_saved_again() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let mut store = Some(restore::Store::open_in(directory.path()).unwrap());
        app.state_dirty = true;
        assert!(!app.checkpoint(&mut store));
        assert_eq!(
            store.as_ref().unwrap().load().unwrap(),
            Some(app.snapshot())
        );

        // What another save left behind survives a checkpoint that finds no change.
        let other = restore::Snapshot {
            version: restore::VERSION,
            projects: Vec::new(),
            active_project: 0,
            native_keys: false,
            overview_sidebar: false,
            overview_sizes: Default::default(),
            resource_width: None,
            background_agents: true,
            legacy_cpu_percent: Default::default(),
        };
        store.as_ref().unwrap().save(&other).unwrap();
        app.state_dirty = true;
        assert!(!app.checkpoint(&mut store));
        assert_eq!(store.as_ref().unwrap().load().unwrap(), Some(other));

        app.native_keys = true;
        app.state_dirty = true;
        assert!(!app.checkpoint(&mut store));
        assert_eq!(
            store.as_ref().unwrap().load().unwrap(),
            Some(app.snapshot())
        );
    }

    #[test]
    fn solo_shell_and_agent_route_edges_relative_to_their_pty() {
        for (kind, inset) in [("shell", 1), ("codex", 0)] {
            let directory = tempfile::tempdir().unwrap();
            let output = directory.path().join("received");
            let (mut app, _queued, _events) = interaction_app();
            let mut session = recording_session(1, directory.path(), app.tx.clone(), &output);
            session.kind = kind.into();
            let parser = session.parser.clone();
            app.project.workspaces[0].sessions.push(session);
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(40, 12)).unwrap();
            draw_frame(&mut app, &mut terminal);
            let width = 40 - 2 * inset;
            let right = inset + width - 1;
            {
                let mut parser = parser.lock();
                for _ in 0..30 {
                    parser.process(b"history\r\n");
                }
                parser.process(format!("\x1b[2J\x1b[1;1HT\x1b[11;{width}HZ").as_bytes());
            }
            draw_frame(&mut app, &mut terminal);
            assert_eq!(app.panes[0].body, Rect::new(inset, 1, width, 11));
            // An inset puts the scrollbar outside the program. An edge-to-edge
            // mouse-aware program owns its full width, including the last column.
            assert_eq!(
                app.panes[0].scrollbar.map(|bar| bar.track.x),
                (inset > 0).then_some(39)
            );
            assert_eq!(terminal.backend().buffer()[(inset, 1)].symbol(), "T");
            assert_eq!(terminal.backend().buffer()[(right, 11)].symbol(), "Z");
            let click = |app: &mut App, column, row| {
                for kind in [
                    MouseEventKind::Down(MouseButton::Left),
                    MouseEventKind::Up(MouseButton::Left),
                ] {
                    app.handle(mouse_event(kind, column, row)).unwrap();
                }
            };
            if inset != 0 {
                // Neither gutter reports its clicks to a mouse-aware program.
                click(&mut app, 0, 1);
                click(&mut app, 39, 11);
            }
            click(&mut app, inset, 1);
            click(&mut app, right, 11);
            let reports = format!("\x1b[<0;1;1M\x1b[<0;1;1m\x1b[<0;{width};11M\x1b[<0;{width};11m");
            wait_for_file(&output, reports.as_bytes());

            parser.lock().process(b"\x1b[?1002l");
            draw_frame(&mut app, &mut terminal);
            assert_eq!(app.panes[0].scrollbar.unwrap().track.x, 39);
            assert_eq!(terminal.backend().buffer()[(right, 11)].symbol(), "Z");
            app.handle(mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                right,
                11,
            ))
            .unwrap();
            assert_eq!(app.selection.as_ref().unwrap().text(), "Z");
            assert!(app.scroll_drag.is_none());

            let session = &mut app.project.workspaces[0].sessions[0];
            session.state = AgentState::Exited;
            session.message = Some("status 1".into());
            draw_frame(&mut app, &mut terminal);
            assert_eq!(app.panes[0].body, Rect::new(inset, 2, width, 10));
            let status: String = (0..40)
                .map(|x| terminal.backend().buffer()[(x, 1)].symbol())
                .collect();
            assert!(status.contains("Ctrl+Shift+P") && status.contains("Exited (status 1)"));
            assert_eq!(terminal.backend().buffer()[(right, 11)].symbol(), "Z");
        }
    }

    #[test]
    fn pointer_motion_does_not_request_a_redraw() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(session);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let body = app.panes[0].body;
        // Over the pane, then over the tab bar.
        for (column, row) in [(body.x + 1, body.y + 1), (1, 0)] {
            assert!(
                !app.handle(mouse_event(MouseEventKind::Moved, column, row))
                    .unwrap()
            );
        }
        // A click is real input.
        assert!(
            app.handle(mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                body.x + 1,
                body.y + 1,
            ))
            .unwrap()
        );
        app.modal = Some(Modal::Confirm(Confirm::Quit(Default::default())));
        assert!(
            !app.handle(mouse_event(MouseEventKind::Moved, 1, 1))
                .unwrap()
        );
    }

    #[test]
    fn drag_and_release_follow_the_pane_that_took_the_press() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let outputs = [
            directory.path().join("left"),
            directory.path().join("right"),
        ];
        for (id, output) in (1..).zip(&outputs) {
            let session = recording_session(id, directory.path(), app.tx.clone(), output);
            app.project.workspaces[0].sessions.push(session);
        }
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(1);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        ui::resize_sessions(&mut app, ratatui::layout::Size::new(120, 24)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let (left, right) = (app.panes[0].body, app.panes[1].body);
        assert!(right.x >= left.right());

        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            left.x + 2,
            left.y + 2,
        ))
        .unwrap();
        assert!(app.mouse_capture.is_some());
        // The pointer crosses into the other pane: the drag and the release stay with the
        // pressed program, clamped to its right edge.
        let (x, y) = (right.x + 5, right.y + 4);
        app.handle(mouse_event(MouseEventKind::Drag(MouseButton::Left), x, y))
            .unwrap();
        app.handle(mouse_event(MouseEventKind::Up(MouseButton::Left), x, y))
            .unwrap();
        assert!(app.mouse_capture.is_none());
        let edge = left.width;
        let received = format!("\x1b[<0;3;3M\x1b[<32;{edge};5M\x1b[<0;{edge};5m");
        wait_for_file(&outputs[0], received.as_bytes());
        // Nothing reached the other pane: its program sees only what is sent to it later.
        app.project.workspaces[0].sessions[1].paste("Z").unwrap();
        wait_for_file(&outputs[1], b"Z");

        // Crit consumed no press this time, so a stray drag belongs to nothing.
        app.handle(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            left.x + 1,
            left.y + 1,
        ))
        .unwrap();
        app.project.workspaces[0].sessions[0].paste("Y").unwrap();
        wait_for_file(&outputs[0], format!("{received}Y").as_bytes());

        // A resize invalidates the remembered pane.
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            left.x + 1,
            left.y + 1,
        ))
        .unwrap();
        assert!(app.mouse_capture.is_some());
        app.handle(Event::Input(crossterm::event::Event::Resize(120, 24)))
            .unwrap();
        assert!(app.mouse_capture.is_none());

        // A release over a dialog hides the pane, but still ends the drag at the program that
        // took the press, so nothing stays captured for a later click.
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            left.x + 1,
            left.y + 1,
        ))
        .unwrap();
        assert!(app.mouse_capture.is_some());
        app.modal = Some(Modal::Confirm(Confirm::Quit(Default::default())));
        app.handle(mouse_event(MouseEventKind::Up(MouseButton::Left), x, y))
            .unwrap();
        app.modal = None;
        assert!(app.mouse_capture.is_none());
        let received = format!("{received}Y\x1b[<0;2;2M\x1b[<0;2;2m\x1b[<0;2;2M\x1b[<0;{edge};5m");
        wait_for_file(&outputs[0], received.as_bytes());
        let tab = app
            .tab_hits
            .iter()
            .find(|hit| hit.workspace == 0)
            .unwrap()
            .area;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle(mouse_event(kind, tab.x, tab.y)).unwrap();
        }
        app.project.workspaces[0].sessions[0].paste("W").unwrap();
        wait_for_file(&outputs[0], format!("{received}W").as_bytes());

        app.project.tiled = true;
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let other = app.panes.iter().find(|p| p.session == 1).unwrap().body;
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            other.x + 2,
            other.y + 1,
        ))
        .unwrap();
        assert_eq!(app.focused_session().unwrap().id, 2);
        app.handle(focus_event(false)).unwrap();
        app.handle(mouse_event(
            MouseEventKind::Up(MouseButton::Left),
            other.x + 3,
            other.y + 1,
        ))
        .unwrap();
        app.project.workspaces[0].sessions[1].paste("Q").unwrap();
        wait_for_file(&outputs[1], b"Z\x1b[<0;3;2M\x1b[<0;3;2mQ");
    }

    #[test]
    fn clipboard_text_reaches_the_focused_session_and_reports_failures() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let output = directory.path().join("pasted");
        let session = recording_session(1, directory.path(), app.tx.clone(), &output);
        app.project.workspaces[0].sessions.push(session);
        app.handle(Event::ClipboardText {
            target: ClipboardTarget::Session(1),
            result: Ok("from the clipboard".into()),
        })
        .unwrap();
        wait_for_file(&output, b"from the clipboard");

        // An open dialog takes the text instead, exactly as a native paste would.
        app.modal = Some(Modal::NewWorktree {
            request: app.new_request(),
            input: String::new(),
            split: None,
            repository: app.focused_repository().unwrap(),
        });
        app.handle(Event::ClipboardText {
            target: app.clipboard_target().unwrap(),
            result: Ok("feature/login".into()),
        })
        .unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::NewWorktree { input, .. }) if input == "feature/login")
        );

        app.handle(Event::ClipboardText {
            target: app.clipboard_target().unwrap(),
            result: Err("no clipboard tool".into()),
        })
        .unwrap();
    }

    #[test]
    fn environment_summary_distinguishes_starting_completed_and_failed_services() {
        let service = |name: &str, state: &str, health: &str, exit_code| compose::Service {
            name: name.into(),
            state: state.into(),
            health: health.into(),
            exit_code,
            ports: Vec::new(),
        };
        let environment = compose::Environment {
            project: "crit-main".into(),
            services: vec![
                service("db", "running", "starting", 0),
                service("migrate", "exited", "", 0),
                service("web", "running", "", 0),
                service("worker", "exited", "", 3),
            ],
        };
        assert_eq!(
            environment_summary("main", &environment),
            "main: ~ db · - migrate · + web · ! worker"
        );
    }

    #[test]
    fn late_clipboard_text_is_dropped_when_focus_moved_on() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let outputs = [
            directory.path().join("main"),
            directory.path().join("other"),
        ];
        for (workspace, (id, output)) in (1..).zip(&outputs).enumerate() {
            let session = recording_session(id, directory.path(), app.tx.clone(), output);
            app.project.workspaces[workspace].sessions.push(session);
        }
        let text = |target| Event::ClipboardText {
            target,
            result: Ok("make deploy".into()),
        };

        // Asked in "main"; focus moved to "other" while the clipboard tool was answering.
        app.project.active = 1;
        app.handle(text(ClipboardTarget::Session(1))).unwrap();

        // Asked with no dialog open; a dialog has opened since.
        app.project.active = 0;
        app.alert = None;
        app.modal = Some(Modal::NewWorktree {
            request: app.new_request(),
            input: String::new(),
            split: None,
            repository: app.focused_repository().unwrap(),
        });
        app.handle(text(ClipboardTarget::Session(1))).unwrap();
        assert!(matches!(&app.modal, Some(Modal::NewWorktree { input, .. }) if input.is_empty()));

        // A second branch form, even for the same checkout, must not inherit the paste.
        let first_form = app.clipboard_target().unwrap();
        app.alert = None;
        app.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        app.run_command(IntentCommand::NewWorktree).unwrap();
        app.handle(text(first_form)).unwrap();
        assert!(matches!(&app.modal, Some(Modal::NewWorktree { input, .. }) if input.is_empty()));

        // Asked from a dialog that has closed since: the terminal behind it must not get it.
        app.modal = None;
        app.alert = None;
        app.handle(text(first_form)).unwrap();

        // Nothing reached either program: each sees only what is sent to it later.
        for (workspace, output) in outputs.iter().enumerate() {
            app.project.workspaces[workspace].sessions[0]
                .paste("!")
                .unwrap();
            wait_for_file(output, b"!");
        }
    }

    #[test]
    fn native_paste_reaches_the_terminal_behind_a_progress_dialog() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let output = directory.path().join("typed");
        let session = recording_session(1, directory.path(), app.tx.clone(), &output);
        app.project.workspaces[0].sessions.push(session);
        app.modal = Some(Modal::Removal {
            tree: "main".into(),
            confirm: Confirm::RemoveWorktree { tree: None },
            error: None,
        });
        let key = |code| {
            Event::Input(crossterm::event::Event::Key(KeyEvent::new(
                code,
                KeyModifiers::NONE,
            )))
        };
        let paste = |text: &str| Event::Input(crossterm::event::Event::Paste(text.into()));

        // Typed keys already reach the terminal in native mode; a paste must follow them.
        app.native_keys = true;
        app.handle(paste("pasted")).unwrap();
        app.handle(key(KeyCode::Char('k'))).unwrap();
        wait_for_file(&output, b"pastedk");

        // Crit's own keys leave the progress dialog alone, and so does a paste.
        app.native_keys = false;
        app.handle(paste("dropped")).unwrap();
        app.native_keys = true;
        app.handle(key(KeyCode::Char('z'))).unwrap();
        wait_for_file(&output, b"pastedkz");
    }

    #[test]
    fn native_mode_failures_do_not_restore_the_origin_dialog() {
        let (mut app, queued, _events) = interaction_app();
        // A failed creation would bring back the branch dialog.
        app.modal = Some(Modal::NewWorktree {
            request: app.new_request(),
            input: "taken".into(),
            split: None,
            repository: app.focused_repository().unwrap(),
        });
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        queued.recv().unwrap();
        app.native_keys = true;
        app.handle(Event::Created {
            project: PathBuf::from("/interaction-fixture/.git"),
            source: PathBuf::from("/interaction-fixture/main"),
            preparation_error: None,
            result: Err("branch is already checked out".into()),
            agent: None,
            split: None,
        })
        .unwrap();
        assert!(app.modal.is_none());
        assert!(app.alert.is_some());
    }

    #[test]
    fn failed_switch_closes_the_picker() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        for (name, order) in [("alpha", 1), ("gamma", 2)] {
            let mut project = Project::terminal(directory.path()).unwrap();
            project.name = name.into();
            project.order = order;
            app.saved_projects.push(project);
        }
        // Looking up the default program for the new project fails after the switch.
        app.settings_path = directory.path().join("settings.json");
        std::fs::write(&app.settings_path, "invalid").unwrap();
        app.modal = Some(Modal::SwitchProject { selected: 1 });
        assert!(
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .is_err()
        );
        // The projects are already reordered; a picker restored now would highlight the wrong one.
        assert_eq!(app.project.name, "gamma");
        assert!(app.modal.is_none());
        let saved: Vec<_> = app.saved_projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(saved, ["fixture", "alpha"]);
    }

    #[test]
    fn unqueued_intent_creation_keeps_the_editable_request() {
        let (mut app, _queued, _events) = interaction_app();
        // The one queue slot still holds the dialog's own destination scan.
        app.open_intent().unwrap();
        let Some(Modal::Intent(dialog)) = &mut app.modal else {
            panic!("expected interpreter dialog");
        };
        dialog.loading = false;
        dialog.pending = true;
        let request = dialog.request;
        app.handle(Event::IntentResolved {
            request,
            result: Ok(Plan::CreateWorktree {
                branch: "login-fix".into(),
                base: None,
                agent: None,
            }),
        })
        .unwrap();
        assert!(matches!(
            &app.modal,
            Some(Modal::Intent(dialog))
                if dialog.error.as_deref().is_some_and(|error| error.starts_with("command queue is busy"))
        ));

        assert!(app.pending_creations.is_empty());
    }

    #[test]
    fn home_opens_a_new_tab_each_time() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = interaction_app();
        app.project = Project::terminal(home.path()).unwrap();
        // Delivers the job the app queued, the way the worker would answer it.
        let deliver = |app: &mut App| {
            let Job::OpenProject {
                request,
                fresh_tab,
                agent,
                ..
            } = queued.recv().unwrap()
            else {
                panic!("expected project opening");
            };
            app.handle(Event::ProjectOpened {
                request,
                agent,
                fresh_tab,
                result: Ok(Project::terminal(home.path()).unwrap()),
            })
            .unwrap();
            fresh_tab
        };
        for tabs in [2, 3] {
            app.action(Action::NewTab).unwrap();
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            assert!(deliver(&mut app), "Home asks for a fresh tab");
            assert_eq!(app.project.workspaces.len(), tabs);
            assert_eq!(app.focused_index(), tabs - 1);
            assert_eq!(app.focused().tree.path, home.path().canonicalize().unwrap());
        }

        // Reopening the folder any other way still selects the tab it already has.
        app.open_path(home.path().to_owned(), None, false).unwrap();
        assert!(!deliver(&mut app));
        assert_eq!(app.project.workspaces.len(), 3);
        assert_eq!(app.focused_index(), 0);

        // Tabs for the same folder survive a restart.
        let store = restore::Store::open_in(state.path()).unwrap();
        let snapshot = app.snapshot();
        assert_eq!(snapshot.projects[0].workspaces.len(), 3);
        store.save(&snapshot).unwrap();
        assert_eq!(store.load().unwrap(), Some(snapshot));
    }

    #[test]
    fn git_home_gets_a_fresh_session_in_its_existing_tab() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[1].sessions.push(session);
        app.project.workspaces[1].tree.path = directory.path().to_owned();
        app.agent_override = Some(AgentKind::Omp);
        app.next_session = 2;
        let reopened = Project {
            custom_name: false,
            repository: app.project.repository.clone(),
            name: "fixture".into(),
            workspaces: vec![Workspace::new(app.project.workspaces[1].tree.clone())],
            trees: Vec::new(),
            active: 0,
            secondary: None,
            secondary_session: None,
            tiled: false,
            focus_secondary: false,
            layout: LayoutMode::Full,
            split_ratio: restore::default_split_ratio(),
            height_ratio: restore::default_split_ratio(),
            grid_sizes: Default::default(),
            order: 0,
        };
        app.open_project(reopened, Some(AgentKind::Shell), true)
            .unwrap();
        // A checkout keeps one tab, whose id metadata and removal look up; it gains a session.
        assert_eq!(app.project.workspaces.len(), 2);
        assert_eq!(app.focused().tree.id, "other");
        assert_eq!(app.focused().sessions.len(), 2);
        assert_eq!(app.focused_session().unwrap().id, 2);
        assert!(
            app.focused()
                .sessions
                .iter()
                .all(|session| session.kind == "shell")
        );
        assert_eq!(app.next_session, 3);
    }

    #[test]
    fn canceling_new_tab_or_its_branch_form_keeps_live_tabs_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(session);
        app.next_session = 2;
        app.agent_override = Some(AgentKind::Omp);
        for branch_form in [false, true] {
            app.action(Action::NewTab).unwrap();
            if branch_form {
                for code in [KeyCode::Down, KeyCode::Down, KeyCode::Enter, KeyCode::Esc] {
                    app.modal_key(KeyEvent::new(code, KeyModifiers::NONE))
                        .unwrap();
                }
                assert!(
                    matches!(&app.modal, Some(Modal::NewTab(picker)) if matches!(picker.step, NewTabStep::Destinations) && picker.selected == 2)
                );
            }
            app.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
                .unwrap();
            assert!(app.modal.is_none());
            assert_eq!(app.project.workspaces.len(), 2);
            assert_eq!(app.focused_index(), 0);
            assert_eq!(app.focused_session().unwrap().id, 1);
            assert!(app.focused_session().unwrap().alive.load(Ordering::Acquire));
            assert_eq!(app.next_session, 2);
            assert!(queued.try_recv().is_err());
        }
    }

    #[test]
    fn new_tab_folder_ignores_canceled_opens_and_retains_failed_drafts() {
        let (mut app, queued, _events) = interaction_app();
        let press = |app: &mut App, key| {
            app.modal_key(KeyEvent::new(key, KeyModifiers::NONE))
                .unwrap()
        };
        app.action(Action::NewTab).unwrap();
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(matches!(queued.try_recv(), Ok(Job::Projects { .. })));
        app.handle(Event::Input(crossterm::event::Event::Paste(
            "/draft/folder".into(),
        )))
        .unwrap();
        press(&mut app, KeyCode::Right);
        let open = |app: &mut App| {
            press(app, KeyCode::Enter);
            let Job::OpenProject {
                request,
                path,
                agent,
                fresh_tab,
            } = queued.try_recv().unwrap()
            else {
                panic!("folder should open directly with its chosen program");
            };
            assert_eq!(path, PathBuf::from("/draft/folder"));
            assert_eq!(agent, Some(AgentKind::Omp));
            assert!(!fresh_tab);
            request
        };
        let first = open(&mut app);
        press(&mut app, KeyCode::Esc);
        let second = open(&mut app);
        let reply = |request, message: &str| Event::ProjectOpened {
            request,
            result: Err(message.into()),
            fresh_tab: false,
            agent: Some(AgentKind::Omp),
        };
        assert!(!app.handle(reply(first, "stale failure")).unwrap());
        assert!(
            matches!(&app.modal, Some(Modal::NewTab(p)) if p.opening == Some(second) && p.error.is_none())
        );
        app.handle(reply(second, "folder missing")).unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::NewTab(p)) if p.error.as_deref() == Some("folder missing")
            && p.opening.is_none() && p.programs[p.program] == AgentKind::Omp
            && matches!(&p.step, NewTabStep::Folder(f) if f.input == "/draft/folder"))
        );
        assert!(app.alert.is_none());
    }

    #[test]
    fn new_tab_branch_failure_restores_program_and_editable_branch() {
        let (mut app, queued, _events) = interaction_app();
        let press = |app: &mut App, key| {
            app.modal_key(KeyEvent::new(key, KeyModifiers::NONE))
                .unwrap()
        };
        app.action(Action::NewTab).unwrap();
        for code in [KeyCode::Down, KeyCode::Down, KeyCode::Enter, KeyCode::Right] {
            press(&mut app, code);
        }
        let target = app.clipboard_target().unwrap();
        app.handle(Event::ClipboardText {
            target,
            result: Ok("feature/again".into()),
        })
        .unwrap();
        press(&mut app, KeyCode::Enter);
        let Job::Create {
            repository,
            branch,
            agent,
            ..
        } = queued.try_recv().unwrap()
        else {
            panic!("expected worktree creation");
        };
        assert_eq!(branch, "feature/again");
        assert_eq!(agent, Some(AgentKind::Omp));
        assert!(app.modal.is_none());
        app.handle(Event::Created {
            project: repository.common_dir,
            source: repository.root,
            result: Err("already exists".into()),
            preparation_error: None,
            agent,
            split: None,
        })
        .unwrap();
        assert!(app.pending_creations.is_empty());
        assert!(
            matches!(&app.modal, Some(Modal::NewTab(p)) if p.error.as_deref() == Some("already exists") && p.programs[p.program] == AgentKind::Omp
            && matches!(&p.step, NewTabStep::Branch {input, ..} if input == "feature/again"))
        );
        press(&mut app, KeyCode::Backspace);
        assert!(
            matches!(&app.modal, Some(Modal::NewTab(p)) if p.error.is_none() && matches!(&p.step, NewTabStep::Branch {input, ..} if input == "feature/agai"))
        );
    }

    #[test]
    fn new_tab_worktree_listing_can_be_canceled_and_preserves_a_live_session() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = interaction_app();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[1].sessions.push(session);
        app.agent_override = Some(AgentKind::Omp);
        let tree = app.project.workspaces[1].tree.clone();
        let press = |app: &mut App, key| {
            app.modal_key(KeyEvent::new(key, KeyModifiers::NONE))
                .unwrap()
        };
        let list = |app: &mut App| {
            press(app, KeyCode::Enter);
            let Job::List {
                request,
                repository,
                agent,
            } = queued.try_recv().unwrap()
            else {
                panic!("expected worktree listing");
            };
            Event::Worktrees {
                request,
                project: repository.common_dir,
                result: Ok(vec![tree.clone()]),
                agent,
            }
        };
        app.action(Action::NewTab).unwrap();
        press(&mut app, KeyCode::End);
        let canceled = list(&mut app);
        press(&mut app, KeyCode::Esc);
        let current = list(&mut app);
        app.handle(canceled).unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::NewTab(p)) if matches!(p.step, NewTabStep::Worktrees { trees: None, .. }))
        );
        app.handle(current).unwrap();
        press(&mut app, KeyCode::Enter);
        assert!(app.modal.is_none());
        assert_eq!(app.focused().tree.id, tree.id);
        assert_eq!(app.focused_session().unwrap().id, 1);
        assert_eq!(app.focused().sessions.len(), 1);
    }

    #[test]
    fn choosing_opencode_reuses_its_live_process_without_starting_omp() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = interaction_app();
        let session = Session::spawn(
            1,
            "opencode",
            None,
            directory.path(),
            &app.socket,
            app.tx.clone(),
            10,
            40,
            Some(("/bin/sleep".into(), vec!["30".into()])),
            false,
            None,
        )
        .unwrap();
        app.project.workspaces[1].sessions.push(session);
        app.next_session = 2;
        app.agent_override = Some(AgentKind::Omp);
        app.project.trees = app
            .project
            .workspaces
            .iter()
            .map(|workspace| workspace.tree.clone())
            .collect();
        let project = app.git_repository().unwrap().common_dir.clone();
        let tree = app.project.workspaces[1].tree.clone();
        app.choose_agent(AgentTarget::Checkout { project, tree })
            .unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.focused().tree.id, "other");
        assert_eq!(app.focused_session().unwrap().kind, "opencode");
        assert_eq!(app.focused_session().unwrap().id, 1);
        assert!(app.focused_session().unwrap().alive.load(Ordering::Acquire));
        assert_eq!(app.next_session, 2);
        assert_eq!(
            app.project
                .workspaces
                .iter()
                .map(|workspace| workspace.sessions.len())
                .sum::<usize>(),
            1
        );
        assert!(queued.try_recv().is_err());
    }

    #[test]
    fn saving_agent_choices_preserves_a_projects_folder_set_while_the_editor_was_open() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let mut editor = SettingsDialog::new(Settings::read_from(&path).unwrap(), path.clone());
        let root = temp.path().join("work code");
        Settings::edit(&path, |settings, _| {
            settings.projects_dir = Some(root.clone())
        })
        .unwrap();
        editor.draft.enabled = vec![AgentKind::OpenCode];
        assert!(editor.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        let saved = Settings::read_from(&path).unwrap();
        assert_eq!(saved.projects_dir.as_ref(), Some(&root));
        assert_eq!(saved.enabled, [AgentKind::OpenCode]);
        assert_eq!(editor.draft, saved);
    }

    #[test]
    fn picker_reloads_profile_and_preserves_an_enabled_cli_override() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _, _) = interaction_app();
        app.settings_path = dir.path().join("settings.json");
        app.agent_override = Some(AgentKind::Claude);
        for (enabled, expected) in [
            (vec![AgentKind::Codex, AgentKind::Claude], AgentKind::Claude),
            (vec![AgentKind::OpenCode], AgentKind::OpenCode),
            (vec![], AgentKind::Shell),
        ] {
            Settings {
                enabled: enabled.clone(),
                ..Settings::default()
            }
            .write_to(&app.settings_path)
            .unwrap();
            app.run_command(IntentCommand::NewSession).unwrap();
            let Some(Modal::ChooseAgent {
                choices, selected, ..
            }) = &app.modal
            else {
                panic!("expected agent picker");
            };
            assert_eq!(choices[*selected], expected);
            assert!(
                choices
                    .iter()
                    .copied()
                    .eq(enabled.iter().copied().chain([AgentKind::Shell]))
            );
            app.action(Action::NewTab).unwrap();
            let Some(Modal::NewTab(launcher)) = &app.modal else {
                panic!("expected new tab");
            };
            assert_eq!(launcher.programs[launcher.program], expected);
            assert!(
                launcher
                    .programs
                    .iter()
                    .copied()
                    .eq(enabled.into_iter().chain([AgentKind::Shell]))
            );
        }
    }

    #[test]
    fn non_utf8_destinations_still_load_in_ask_crit() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let (mut app, queued, _events) = interaction_app();
        app.open_intent().unwrap();
        let Job::IntentTargets { request, .. } = queued.recv().unwrap() else {
            panic!("expected the destination scan");
        };
        let exact = std::ffi::OsString::from_vec(b"/x/caf\xe9".to_vec());
        app.handle(Event::IntentTargets {
            request,
            result: Ok(vec![IntentTarget {
                id: 0,
                kind: "project",
                name: "caf".into(),
                path: PathBuf::from(&exact),
                branch: None,
            }]),
        })
        .unwrap();
        let Some(Modal::Intent(dialog)) = &app.modal else {
            panic!("expected interpreter dialog");
        };
        assert!(!dialog.stale);
        assert!(dialog.error.is_none());
        assert!(dialog.context["targets"][0]["path"].is_string());
        // Navigation still gets the exact bytes.
        assert_eq!(
            dialog.targets[0].path.as_os_str().as_bytes(),
            exact.as_bytes()
        );
    }

    #[test]
    fn stale_project_scan_keeps_the_picker_selection() {
        let (mut app, queued, _events) = interaction_app();
        app.run_command(IntentCommand::OpenProject).unwrap();
        let Job::Projects { request, .. } = queued.recv().unwrap() else {
            panic!("expected a project scan");
        };
        let scan = |request| Event::Projects {
            request,
            projects: ["alpha", "beta", "gamma"]
                .iter()
                .map(|name| PathBuf::from("/projects").join(name))
                .collect(),
        };
        let selected = |app: &App| match &app.modal {
            Some(Modal::OpenProject(picker)) => picker.selected,
            _ => panic!("expected project picker"),
        };
        app.handle(scan(request)).unwrap();
        for _ in 0..2 {
            app.modal_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                .unwrap();
        }
        assert_eq!(selected(&app), 2);
        // The scan of a picker that was closed meanwhile must not reset this one's highlight.
        app.handle(scan(request + 1)).unwrap();
        assert_eq!(selected(&app), 2);
    }

    #[test]
    fn intent_targets_trim_discovered_projects_to_budget() {
        let tree = |branch: &str| Worktree {
            id: branch.into(),
            path: PathBuf::from("/work/app").join(branch),
            branch: branch.into(),
            head: String::new(),
            is_main: false,
            locked: false,
            bare: false,
            prunable: false,
        };
        let open = vec![
            PathBuf::from("/work/open/app"),
            PathBuf::from("/work/open/api"),
        ];
        // A scan of a huge organization, which also finds the projects that are open.
        let discovered: Vec<_> = (0..4_000)
            .map(|n| PathBuf::from(format!("/work/org/project-{n:04}")))
            .chain(open.iter().cloned())
            .collect();
        let targets = ranked_intent_targets(
            vec![tree("main"), tree("fix-login")],
            &open,
            discovered.clone(),
        );

        let order: Vec<_> = targets
            .iter()
            .take(5)
            .map(|target| (target.kind, target.path.to_str().unwrap()))
            .collect();
        assert_eq!(
            order,
            [
                ("worktree", "/work/app/main"),
                ("worktree", "/work/app/fix-login"),
                ("project", "/work/open/api"),
                ("project", "/work/open/app"),
                ("project", "/work/org/project-0000"),
            ]
        );
        assert!(
            targets
                .iter()
                .enumerate()
                .all(|(index, target)| target.id == index)
        );
        // Open projects are listed once, and the discovered tail is cut at the budget.
        let listed = |path: &str| targets.iter().filter(|t| t.path == Path::new(path)).count();
        assert_eq!(listed("/work/open/app"), 1);
        assert_eq!(listed("/work/org/project-3999"), 0);
        let size = serde_json::to_string(&targets).unwrap().len();
        assert!(
            (INTENT_TARGET_BUDGET - 4 * 1024..56 * 1024).contains(&size),
            "{size} bytes"
        );

        // A small scan is kept whole.
        let small = ranked_intent_targets(Vec::new(), &open, discovered[..3].to_vec());
        assert_eq!(small.len(), 5);
    }

    #[test]
    fn closing_focused_primary_collapses_to_visible_peer() {
        // The visible peer stays, whichever tabs surround it.
        for order in [["b", "a", "c"], ["c", "a", "b"], ["a", "b", "c"]] {
            let (mut app, _queued, _events) = interaction_app();
            app.project.workspaces = order
                .into_iter()
                .map(|branch| {
                    Workspace::new(Worktree {
                        id: branch.into(),
                        path: PathBuf::from("/interaction-fixture").join(branch),
                        branch: branch.into(),
                        head: String::new(),
                        is_main: false,
                        locked: false,
                        bare: false,
                        prunable: false,
                    })
                })
                .collect();
            let position = |label: &str| order.iter().position(|branch| *branch == label).unwrap();
            app.project.active = position("a");
            app.project.secondary = Some(position("b"));
            app.project.layout = LayoutMode::Vertical;
            app.close_workspace();
            assert!(app.project.layout == LayoutMode::Full, "{order:?}");
            assert!(app.project.secondary.is_none(), "{order:?}");
            assert_eq!(app.project.workspaces.len(), 2, "{order:?}");
            assert_eq!(app.focused().label(), "b", "{order:?}");
        }
    }

    #[test]
    fn paste_input_separates_pasted_lines_with_single_spaces() {
        let mut input = String::new();
        paste_input(
            &mut input,
            "\r\nfix login\r\n\r\nthen\tdeploy\x1b[2J\n",
            4096,
        );
        assert_eq!(input, "fix login then deploy[2J ");

        // The byte limit still applies to the separator.
        let mut input = String::new();
        paste_input(&mut input, "ab", 3);
        paste_input(&mut input, "\ncd", 3);
        assert_eq!(input, "ab ");
    }

    #[test]
    fn moved_worktree_is_reassociated_by_branch() {
        let (mut app, queued, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[1].sessions.push(session);
        let metadata = |trees: Vec<Worktree>| {
            Event::Metadata(vec![(PathBuf::from("/interaction-fixture/.git"), trees)])
        };
        let main = app.project.workspaces[0].tree.clone();
        // `git worktree move` keeps the branch but changes the path, and with it the id.
        let mut moved = app.project.workspaces[1].tree.clone();
        // The window was opened from this checkout and another workspace uses it as its source.
        app.project.repository.as_mut().unwrap().root = moved.path.clone();
        app.project.workspaces[0].source = Some(moved.path.clone());
        moved.id = "other-moved".into();
        moved.path = PathBuf::from("/interaction-fixture/other-moved");

        // Two unopened checkouts on the branch are ambiguous, so nothing is guessed.
        let mut twin = moved.clone();
        twin.id = "other-twin".into();
        assert!(
            !app.handle(metadata(vec![main.clone(), moved.clone(), twin]))
                .unwrap()
        );
        assert_eq!(app.project.workspaces[1].tree.id, "other");

        assert!(
            app.handle(metadata(vec![main.clone(), moved.clone()]))
                .unwrap()
        );
        assert_eq!(app.project.workspaces.len(), 2);
        assert_eq!(app.project.workspaces[1].tree.id, "other-moved");
        assert_eq!(app.project.workspaces[1].tree.path, moved.path);
        assert_eq!(app.project.path(), moved.path);
        let saved = &app.snapshot().projects[0].workspaces;
        assert_eq!(saved[1].path, moved.path);
        assert_eq!(saved[0].source.as_deref(), Some(moved.path.as_path()));
        assert!(app.state_dirty);

        // A later rename in the new location updates the label like any other checkout.
        moved.branch = "renamed".into();
        assert!(
            app.handle(metadata(vec![main.clone(), moved.clone()]))
                .unwrap()
        );
        assert_eq!(app.project.workspaces[1].label(), "renamed");

        // Reopening the moved checkout selects its tab instead of adding another.
        app.run_command(IntentCommand::OpenWorktree).unwrap();
        let Job::List {
            request,
            repository,
            ..
        } = queued.recv().unwrap()
        else {
            panic!("expected worktree listing");
        };
        app.handle(Event::Worktrees {
            request,
            project: repository.common_dir,
            result: Ok(vec![main, moved]),
            agent: None,
        })
        .unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .unwrap();
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.project.workspaces.len(), 2);
        assert_eq!(app.focused().tree.id, "other-moved");
    }

    #[test]
    fn checkout_refresh_tracks_flags_and_requires_a_unique_move_origin() {
        let (mut app, _, _) = interaction_app();
        let project = &mut app.project;
        let main = project.workspaces[0].tree.clone();
        let mut linked = project.workspaces[1].tree.clone();
        linked.locked = true;
        assert_eq!(
            project.refresh_workspaces(&[main.clone(), linked.clone()], true),
            (true, false)
        );
        assert!(project.workspaces[1].tree.locked);

        let mut twin = linked.clone();
        twin.id = "twin".into();
        twin.path = PathBuf::from("/twin");
        project.workspaces.push(Workspace::new(twin.clone()));
        let mut candidate = linked.clone();
        candidate.id = "moved".into();
        candidate.path = PathBuf::from("/moved");
        assert_eq!(
            project.refresh_workspaces(&[main.clone(), candidate.clone()], true),
            (false, false)
        );
        assert_eq!(project.workspaces[1].tree.path, linked.path);
        assert_eq!(project.workspaces[2].tree.path, twin.path);

        project.workspaces.pop();
        candidate.prunable = true;
        assert_eq!(
            project.refresh_workspaces(&[main, candidate], true),
            (false, false)
        );
        assert_eq!(project.workspaces[1].tree.path, linked.path);
    }

    fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Input(crossterm::event::Event::Mouse(
            crossterm::event::MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
        ))
    }

    /// The outer terminal's report that its window gained or lost focus.
    fn focus_event(gained: bool) -> Event {
        Event::Input(if gained {
            crossterm::event::Event::FocusGained
        } else {
            crossterm::event::Event::FocusLost
        })
    }

    /// A live pane running `/bin/sleep`.
    fn sleeping_session(app: &App, directory: &Path, id: u64) -> Session {
        Session::spawn(
            id,
            "shell",
            None,
            directory,
            &app.socket,
            app.tx.clone(),
            10,
            40,
            Some(("/bin/sleep".into(), vec!["30".into()])),
            false,
            None,
        )
        .unwrap()
    }

    /// A pane whose program appends every byte it receives to `output`, with mouse
    /// reporting on. Returns once the program has put its terminal in raw mode.
    fn recording_session(
        id: u64,
        directory: &Path,
        tx: SyncSender<Event>,
        output: &Path,
    ) -> Session {
        let session = Session::spawn(
            id,
            "shell",
            None,
            directory,
            &directory.join("unused.sock"),
            tx,
            10,
            40,
            Some((
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "stty raw -echo; printf ready; exec cat > \"$0\"".into(),
                    output.to_string_lossy().into_owned(),
                ],
            )),
            false,
            None,
        )
        .unwrap();
        // Enabled here rather than by the program, whose own output would race the test.
        session.parser.lock().process(b"\x1b[?1002h\x1b[?1006h");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !session.parser.lock().screen().contents().contains("ready") {
            assert!(
                Instant::now() < deadline,
                "the recording program never started"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        session
    }

    /// Waits until `path` holds `expected.len()` bytes, then requires them to match.
    fn wait_for_file(path: &Path, expected: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let contents = std::fs::read(path).unwrap_or_default();
            if contents.len() >= expected.len() {
                assert_eq!(
                    String::from_utf8_lossy(&contents),
                    String::from_utf8_lossy(expected)
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{} holds {:?}, expected {:?}",
                path.display(),
                String::from_utf8_lossy(&contents),
                String::from_utf8_lossy(expected)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub(super) fn interaction_app() -> (App, mpsc::Receiver<Job>, mpsc::Receiver<Event>) {
        let (tx, events) = mpsc::sync_channel(8);
        let (jobs, queued) = mpsc::sync_channel(1);
        let root = PathBuf::from("/interaction-fixture");
        let app = App {
            split_dividers: Vec::new(),
            split_drag: None,
            project: Project {
                custom_name: false,
                secondary_session: None,
                trees: Vec::new(),
                repository: Some(worktree::Repository {
                    root: root.clone(),
                    common_dir: root.join(".git"),
                }),
                name: "fixture".into(),
                workspaces: ["main", "other"]
                    .into_iter()
                    .map(|branch| {
                        Workspace::new(Worktree {
                            id: branch.into(),
                            path: root.join(branch),
                            branch: branch.into(),
                            head: String::new(),
                            is_main: branch == "main",
                            locked: false,
                            bare: false,
                            prunable: false,
                        })
                    })
                    .collect(),
                active: 0,
                secondary: None,
                tiled: false,
                focus_secondary: false,
                layout: LayoutMode::Full,
                order: 0,
                split_ratio: restore::default_split_ratio(),
                height_ratio: restore::default_split_ratio(),
                grid_sizes: Default::default(),
            },
            saved_projects: Vec::new(),
            checks: Vec::new(),
            unsaved_window: false,
            native_keys: false,
            overview_sidebar: false,
            overview_sizes: Default::default(),
            remote_jobs: Vec::new(),
            link: None,
            link_ids: LinkIds::new(),
            link_requests: HashMap::new(),
            link_transfers: HashMap::new(),
            link_opens: HashMap::new(),
            resource_width: None,
            background_agents: false,
            modal: None,
            alert: None,
            panes: Vec::new(),
            next_panes: Vec::new(),
            visible_sessions: Vec::new(),
            scroll_drag: None,
            mouse_capture: None,
            selection: None,
            tab_hits: Vec::new(),
            chat_strip: ChatStrip::default(),
            tab_views: Vec::new(),
            tab_motion: Default::default(),
            window_colors: None,
            colors_pending: false,
            chrome_hits: Vec::new(),
            zoomed: false,
            worktree_pane: None,
            worktree_hits: Vec::new(),
            worktree_area: None,
            resources_drag: false,
            dialogs: Default::default(),
            interaction_visible: true,
            window_focused: true,
            should_quit: false,
            settings: Settings::default(),
            settings_path: PathBuf::from("/crit-test-fixture/settings.json"),
            tool_dialog: None,
            agent_override: Some(AgentKind::Shell),
            next_session: 1,
            next_request: 1,
            pending_creations: VecDeque::new(),
            pending_removals: HashMap::new(),
            service_jobs: HashSet::new(),
            state_dirty: false,
            last_saved: None,
            metadata_pending: false,
            metadata_checked: Instant::now() - App::METADATA_INTERVAL,
            socket: root.join("agent.sock"),
            tx,
            jobs,
            clipboard: Default::default(),
            outer_keys: OuterKeys::None,
            sandbox: None,
            sandbox_cleaning: false,
            sandbox_due: Instant::now(),
        };
        (app, queued, events)
    }

    #[test]
    fn split_menu_wraps_between_new_worktree_and_terminal() {
        let (mut app, queued, _events) = interaction_app();
        for layout in [LayoutMode::Vertical, LayoutMode::Horizontal] {
            app.split(layout).unwrap();
            for (code, expected) in [
                (KeyCode::Up, 1),
                (KeyCode::Up, 0),
                (KeyCode::Down, 1),
                (KeyCode::Down, 0),
                (KeyCode::BackTab, 1),
                (KeyCode::Tab, 0),
                (KeyCode::End, 1),
                (KeyCode::Home, 0),
            ] {
                app.modal_key(KeyEvent::new(code, KeyModifiers::NONE))
                    .unwrap();
                assert!(
                    matches!(&app.modal, Some(Modal::Split { selected, .. }) if *selected == expected)
                );
            }
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            assert!(
                matches!(&app.modal, Some(Modal::NewWorktree { input, split: Some(pending), .. })
                    if input.is_empty() && *pending == layout)
            );
            assert!(queued.try_recv().is_err());
        }
    }

    #[test]
    fn split_terminal_opens_a_shell_beside_the_focused_agent() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        // A real folder, since the shell starts there.
        app.project.workspaces[0].tree.path = directory.path().to_owned();
        let mut agent = sleeping_session(&app, directory.path(), 1);
        agent.kind = "omp".into();
        app.project.workspaces[0].sessions.push(agent);
        app.next_session = 2;
        app.modal = Some(Modal::Split {
            layout: LayoutMode::Vertical,
            selected: 1,
            pointer: NewTabPointer::default(),
        });
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        let sessions = &app.project.workspaces[0].sessions;
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            (sessions[0].kind.as_str(), sessions[1].kind.as_str()),
            ("omp", "shell")
        );
        // The shell takes the new pane and the focus; the agent keeps its pane.
        assert_eq!(app.project.layout, LayoutMode::Vertical);
        assert_eq!(app.project.secondary, Some(0));
        assert_eq!(app.project.secondary_session, Some(1));
        assert!(app.project.focus_secondary);
        assert_eq!(app.project.workspaces[0].selected, 0);
        assert_eq!(app.focused_session().unwrap().kind, "shell");
        // The agent quitting leaves the terminal at full width, not another agent.
        app.handle(exited(1, true)).unwrap();
        assert_eq!(app.project.layout, LayoutMode::Full);
        assert_eq!(app.focused().sessions.len(), 1);
        assert_eq!(app.focused_session().unwrap().kind, "shell");
    }

    #[test]
    fn canceled_worktree_listing_cannot_replace_a_newer_dialog() {
        let (mut app, queued, _events) = interaction_app();
        app.run_command(IntentCommand::OpenWorktree).unwrap();
        let Job::List {
            request,
            repository,
            ..
        } = queued.recv().unwrap()
        else {
            panic!("expected worktree listing");
        };
        app.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        app.modal = Some(Modal::Confirm(Confirm::Quit(Default::default())));
        let tree = app.project.workspaces[1].tree.clone();
        app.handle(Event::Worktrees {
            request,
            project: repository.common_dir.clone(),
            result: Ok(vec![tree.clone()]),
            agent: None,
        })
        .unwrap();
        assert!(matches!(app.modal, Some(Modal::Confirm(Confirm::Quit(_)))));
        assert!(!app.should_quit);

        app.run_command(IntentCommand::OpenWorktree).unwrap();
        let Job::List {
            request: current, ..
        } = queued.recv().unwrap()
        else {
            panic!("expected replacement listing");
        };
        app.handle(Event::Worktrees {
            request,
            project: repository.common_dir.clone(),
            result: Err("stale failure".into()),
            agent: None,
        })
        .unwrap();
        assert!(matches!(app.modal, Some(Modal::Loading { request, .. }) if request == current));
        app.handle(Event::Worktrees {
            request: current,
            project: repository.common_dir,
            result: Ok(vec![tree]),
            agent: None,
        })
        .unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::OpenWorktree { trees, .. }) if trees[0].id == "other")
        );
    }

    #[test]
    fn canceled_project_open_cannot_complete_a_replacement_picker() {
        let (mut app, queued, _events) = interaction_app();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut requests = Vec::new();
        for path in ["/cancelled", "/replacement"] {
            app.run_command(IntentCommand::OpenProject).unwrap();
            let Job::Projects { request: scan, .. } = queued.try_recv().unwrap() else {
                panic!("expected project scan");
            };
            let Some(Modal::OpenProject(picker)) = &mut app.modal else {
                panic!("expected project picker");
            };
            picker.input = path.into();
            app.modal_key(enter).unwrap();
            app.modal_key(enter).unwrap();
            app.handle(Event::Projects {
                request: scan,
                projects: Vec::new(),
            })
            .unwrap();
            let Job::OpenProject { request, .. } = queued.try_recv().unwrap() else {
                panic!("expected project opening");
            };
            requests.push(request);
            if path == "/cancelled" {
                app.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
                    .unwrap();
            }
        }
        let directory = tempfile::tempdir().unwrap();
        assert!(
            !app.handle(Event::ProjectOpened {
                request: requests[0],
                agent: None,
                fresh_tab: false,
                result: Ok(Project::terminal(directory.path()).unwrap()),
            })
            .unwrap()
        );
        assert_eq!(app.project.name, "fixture");
        assert!(app.saved_projects.is_empty());
        app.handle(Event::ProjectOpened {
            request: requests[1],
            agent: None,
            fresh_tab: false,
            result: Err("replacement unavailable".into()),
        })
        .unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::OpenProject(picker)) if !picker.pending && !picker.searching && picker.input == "/replacement")
        );
    }

    #[test]
    fn failed_interpreted_navigation_restores_the_editable_request() {
        let (mut app, queued, _events) = interaction_app();
        app.open_intent().unwrap();
        queued.recv().unwrap();
        let Some(Modal::Intent(dialog)) = &mut app.modal else {
            panic!("expected interpreter dialog");
        };
        dialog.input = "open gone".into();
        dialog.loading = false;
        dialog.pending = true;
        dialog.targets.push(IntentTarget {
            id: 0,
            kind: "project",
            name: "gone".into(),
            path: PathBuf::from("/gone"),
            branch: None,
        });
        Arc::make_mut(&mut dialog.conversation).push(serde_json::json!({
            "role": "user", "content": dialog.input,
        }));
        let request = dialog.request;
        app.handle(Event::IntentResolved {
            request,
            result: Ok(Plan::Open {
                target: 0,
                agent: None,
            }),
        })
        .unwrap();
        let Job::OpenProject { request, .. } = queued.recv().unwrap() else {
            panic!("expected project opening");
        };
        app.handle(Event::ProjectOpened {
            request,
            agent: None,
            fresh_tab: false,
            result: Err("folder disappeared".into()),
        })
        .unwrap();
        let Some(Modal::Intent(dialog)) = &app.modal else {
            panic!("failed navigation discarded the request");
        };
        assert_eq!(dialog.input, "open gone");
        assert_eq!(dialog.error.as_deref(), Some("folder disappeared"));
        assert!(!dialog.pending);
        assert!(dialog.conversation.is_empty());
    }

    #[test]
    fn modal_errors_preserve_selection_input_and_confirmation_for_retry() {
        let (mut app, queued, _events) = interaction_app();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let repository = app.project.repository.take();
        let selected = COMMANDS
            .iter()
            .position(|(_, command)| *command == IntentCommand::NewWorktree)
            .unwrap();
        app.modal = Some(Modal::Commands(CommandPalette {
            selected,
            ..CommandPalette::new(0)
        }));
        assert!(app.modal_key(enter).is_err());
        assert!(
            matches!(app.modal, Some(Modal::Commands(ref palette)) if palette.selected == selected)
        );
        app.project.repository = repository;
        app.jobs
            .try_send(Job::Projects {
                request: 0,
                base: PathBuf::new(),
            })
            .unwrap();
        app.modal = Some(Modal::NewWorktree {
            request: app.new_request(),
            input: "typed-branch".into(),
            split: Some(LayoutMode::Vertical),
            repository: app.focused_repository().unwrap(),
        });
        app.modal_key(enter).unwrap();
        assert!(matches!(&app.modal, Some(Modal::ChooseAgent {
            target: AgentTarget::NewWorktree { branch, split: Some(LayoutMode::Vertical), .. }, ..
        }) if branch == "typed-branch"));
        assert!(app.modal_key(enter).is_err());
        assert!(matches!(&app.modal, Some(Modal::ChooseAgent {
            target: AgentTarget::NewWorktree { branch, .. }, ..
        }) if branch == "typed-branch"));
        assert!(app.pending_creations.is_empty());
        queued.recv().unwrap();
        app.modal_key(enter).unwrap();
        assert!(
            matches!(queued.recv().unwrap(), Job::Create { branch, .. } if branch == "typed-branch")
        );
        assert!(app.modal.is_none());
        app.jobs
            .try_send(Job::Projects {
                request: 0,
                base: PathBuf::new(),
            })
            .unwrap();
        app.modal = Some(Modal::Confirm(Confirm::StopEnvironment));
        assert!(
            app.modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
                .is_err()
        );
        assert!(matches!(
            app.modal,
            Some(Modal::Confirm(Confirm::StopEnvironment))
        ));
        app.modal_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.modal.is_none());
    }

    #[test]
    fn failed_creation_restores_branch_and_split_without_overwriting_new_dialogs() {
        let (mut app, queued, _events) = interaction_app();
        let submit = |app: &mut App| {
            app.modal = Some(Modal::NewWorktree {
                request: app.new_request(),
                input: "existing-branch".into(),
                split: Some(LayoutMode::Horizontal),
                repository: app.focused_repository().unwrap(),
            });
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
        };
        let failed = || Event::Created {
            project: PathBuf::from("/interaction-fixture/.git"),
            source: PathBuf::from("/interaction-fixture/main"),
            preparation_error: None,
            result: Err("branch already checked out".into()),
            agent: None,
            split: Some(LayoutMode::Horizontal),
        };
        submit(&mut app);
        queued.recv().unwrap();
        app.handle(failed()).unwrap();
        assert!(app.pending_creations.is_empty());
        assert!(
            matches!(&app.modal, Some(Modal::NewWorktree { input, split: Some(LayoutMode::Horizontal), .. }) if input == "existing-branch")
        );
        app.modal_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
            .unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::NewWorktree { input, .. }) if input == "existing-branc")
        );
        submit(&mut app);
        queued.recv().unwrap();
        app.modal = Some(Modal::Confirm(Confirm::Quit(Default::default())));
        app.handle(failed()).unwrap();
        assert!(matches!(app.modal, Some(Modal::Confirm(Confirm::Quit(_)))));
        assert!(app.pending_creations.is_empty());
        submit(&mut app);
        queued.recv().unwrap();
        app.project.active = 1;
        app.handle(failed()).unwrap();
        assert!(
            app.modal.is_none(),
            "do not restore a dialog onto a different worktree"
        );
    }

    #[test]
    fn creation_completion_does_not_retarget_an_open_confirmation() {
        let (mut app, _queued, _events) = interaction_app();
        app.modal = Some(Modal::Confirm(Confirm::CloseWorktree { selected: 2 }));
        let mut tree = app.project.workspaces[1].tree.clone();
        tree.id = "created".into();
        app.handle(Event::Created {
            project: PathBuf::from("/interaction-fixture/.git"),
            source: PathBuf::from("/interaction-fixture/main"),
            preparation_error: None,
            result: Ok(tree),
            agent: None,
            split: Some(LayoutMode::Vertical),
        })
        .unwrap();
        assert_eq!(app.focused().tree.id, "main");
        assert!(app.project.layout == LayoutMode::Full);
        assert_eq!(app.project.workspaces.len(), 3);
        assert!(matches!(
            app.modal,
            Some(Modal::Confirm(Confirm::CloseWorktree { .. }))
        ));
        app.modal_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.project.workspaces.len(), 3);
    }

    #[test]
    fn collapsing_split_keeps_the_focused_worktree_for_every_entry_point() {
        let (mut app, _queued, _events) = interaction_app();
        for entry in 0..3 {
            app.project.active = 0;
            app.project.secondary = Some(1);
            app.project.focus_secondary = true;
            app.project.layout = if entry == 2 {
                LayoutMode::Horizontal
            } else {
                LayoutMode::Vertical
            };
            match entry {
                0 => app.split(LayoutMode::Vertical).unwrap(),
                1 => app.run_command(IntentCommand::FullWidth).unwrap(),
                _ => app.action(Action::CycleLayout).unwrap(),
            }
            assert!(app.project.layout == LayoutMode::Full);
            assert_eq!(app.focused().tree.id, "other");
            assert_eq!(app.project.active, 1);
            assert!(app.project.secondary.is_none());
            assert!(!app.project.focus_secondary);
        }
    }

    #[test]
    fn hidden_ui_rejects_confirmation_and_input_but_keeps_escape_and_shutdown() {
        let (mut app, queued, _events) = interaction_app();
        let input = |code| {
            Event::Input(crossterm::event::Event::Key(KeyEvent::new(
                code,
                KeyModifiers::NONE,
            )))
        };
        app.handle(Event::Input(crossterm::event::Event::Resize(29, 9)))
            .unwrap();
        assert!(!app.interaction_visible);
        app.modal = Some(Modal::Confirm(Confirm::Quit(Default::default())));
        assert!(!app.handle(input(KeyCode::Char('y'))).unwrap());
        assert!(!app.should_quit);
        assert!(matches!(app.modal, Some(Modal::Confirm(Confirm::Quit(_)))));
        app.handle(input(KeyCode::Esc)).unwrap();
        assert!(app.modal.is_none());
        app.handle(input(KeyCode::F(10))).unwrap();
        assert!(
            app.modal.is_none(),
            "hidden shortcuts must not open invisible dialogs"
        );
        app.modal = Some(Modal::NewWorktree {
            request: app.new_request(),
            input: "kept".into(),
            split: None,
            repository: app.focused_repository().unwrap(),
        });
        app.handle(input(KeyCode::Char('x'))).unwrap();
        app.handle(Event::Input(crossterm::event::Event::Paste(
            "hidden".into(),
        )))
        .unwrap();
        app.handle(input(KeyCode::Enter)).unwrap();
        assert!(matches!(&app.modal, Some(Modal::NewWorktree { input, .. }) if input == "kept"));
        assert!(queued.try_recv().is_err());
        app.handle(input(KeyCode::F(12))).unwrap();
        assert!(app.native_keys);
        assert!(
            app.handle(Event::Input(crossterm::event::Event::Resize(80, 24)))
                .unwrap()
        );
        assert!(app.interaction_visible);
        app.handle(Event::Shutdown).unwrap();
        assert!(app.should_quit);
    }

    #[test]
    fn failed_interpreted_creation_restores_editable_request_and_error() {
        let (mut app, queued, _events) = interaction_app();
        app.open_intent().unwrap();
        queued.recv().unwrap();
        let Some(Modal::Intent(dialog)) = &mut app.modal else {
            panic!("expected interpreter dialog");
        };
        dialog.input = "Create branch taken".into();
        dialog.loading = false;
        dialog.pending = true;
        Arc::make_mut(&mut dialog.conversation).push(serde_json::json!({
            "role": "user", "content": dialog.input,
        }));
        let request = dialog.request;
        app.handle(Event::IntentResolved {
            request,
            result: Ok(Plan::CreateWorktree {
                branch: "taken".into(),
                base: None,
                agent: None,
            }),
        })
        .unwrap();
        assert!(app.modal.is_none());
        assert!(matches!(queued.recv().unwrap(), Job::Create { branch, .. } if branch == "taken"));
        app.handle(Event::Created {
            project: PathBuf::from("/interaction-fixture/.git"),
            source: PathBuf::from("/interaction-fixture/main"),
            preparation_error: None,
            result: Err("branch is already checked out".into()),
            agent: None,
            split: None,
        })
        .unwrap();
        let Some(Modal::Intent(dialog)) = &app.modal else {
            panic!("failed creation must restore the original request");
        };
        assert_eq!(dialog.input, "Create branch taken");
        assert_eq!(
            dialog.error.as_deref(),
            Some("branch is already checked out")
        );
        assert!(dialog.conversation.is_empty());
        assert!(!dialog.pending);
        app.modal_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
            .unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::Intent(dialog)) if dialog.input == "Create branch take")
        );
    }

    #[test]
    fn removing_an_unfocused_checkout_preserves_confirmation_target_and_split() {
        let (mut app, _queued, _events) = interaction_app();
        let mut third = app.project.workspaces[1].tree.clone();
        third.id = "third".into();
        app.project.workspaces.push(Workspace::new(third));
        app.project.secondary = Some(2);
        app.project.focus_secondary = true;
        app.project.layout = LayoutMode::Vertical;
        app.modal = Some(Modal::Confirm(Confirm::CloseWorktree { selected: 2 }));
        app.handle(Event::Removed {
            tree: "other".into(),
            result: Ok(()),
            scratch: None,
        })
        .unwrap();
        assert_eq!(app.focused().tree.id, "third");
        assert!(app.project.layout == LayoutMode::Vertical);
        assert_eq!(app.project.secondary, Some(1));
        assert!(matches!(
            app.modal,
            Some(Modal::Confirm(Confirm::CloseWorktree { .. }))
        ));
    }

    #[test]
    fn removal_warns_when_the_checkouts_scratch_stays() {
        let (mut app, _queued, _events) = interaction_app();
        app.handle(Event::Removed {
            tree: "other".into(),
            result: Ok(()),
            scratch: Some("Permission denied (os error 13)".into()),
        })
        .unwrap();
        assert_eq!(app.project.workspaces.len(), 1);
        assert!(app.alert.is_some());
    }

    #[test]
    fn sandbox_passes_run_on_an_idle_thread_of_their_own_and_report() {
        let root = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::at(root.path(), false);
        let folder = tempfile::tempdir().unwrap();
        let scratch = sandbox.workspace(folder.path()).unwrap();
        std::fs::write(scratch.dir.join("clone"), vec![1; 8192]).unwrap();
        // A recently used missing folder can still have live panes in another window.
        drop(folder);
        let open = tempfile::tempdir().unwrap();
        let kept = sandbox.workspace(open.path()).unwrap();
        let (tx, events) = mpsc::sync_channel(4);
        let jobs = start_worker(tx, Some(sandbox)).unwrap();
        jobs.send(Job::CleanSandbox {
            open: vec![open.path().to_owned()],
        })
        .unwrap();
        let Event::SandboxCleaned(Ok(report)) =
            events.recv_timeout(Duration::from_secs(10)).unwrap()
        else {
            panic!("the pass did not report");
        };
        assert_eq!(report, sandbox::CleanReport::default());
        assert!(scratch.dir.exists() && kept.dir.exists());
        // A worker without a sandbox still ends every pass it is given with a report.
        let (tx, events) = mpsc::sync_channel(4);
        let jobs = start_worker(tx, None).unwrap();
        jobs.send(Job::CleanSandbox { open: Vec::new() }).unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(10)).unwrap(),
            Event::SandboxCleaned(Ok(report)) if report == sandbox::CleanReport::default()
        ));
    }

    #[test]
    fn deleting_a_checkout_removes_its_scratch_and_nothing_else() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &[
                "-c",
                "user.name=Crit Test",
                "-c",
                "user.email=crit@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        ] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(status.success());
        }
        let repository = worktree::discover(&root).unwrap();
        let tree = worktree::create(&repository, "scratch-test", None).unwrap();
        let sandbox = Sandbox::at(&directory.path().join("sandbox"), false);
        std::fs::create_dir(sandbox.root()).unwrap();
        let scratch = sandbox.workspace(&tree.path).unwrap();
        std::fs::write(scratch.dir.join("venv"), "packages").unwrap();
        let kept = sandbox.workspace(&root).unwrap();
        let (tx, events) = mpsc::sync_channel(4);
        let jobs = start_worker(tx, Some(sandbox)).unwrap();
        jobs.send(Job::Remove {
            repository,
            tree: tree.clone(),
        })
        .unwrap();
        let Event::Removed {
            tree: removed,
            result,
            scratch: warning,
        } = events.recv_timeout(Duration::from_secs(30)).unwrap()
        else {
            panic!("the removal did not report");
        };
        assert_eq!(removed, tree.id);
        assert_eq!((result, warning), (Ok(()), None));
        assert!(!tree.path.exists() && !scratch.dir.exists());
        assert!(kept.dir.join(".crit-workspace").exists());
    }

    #[test]
    fn the_sandbox_is_cleaned_at_startup_then_daily_one_pass_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = interaction_app();
        app.clean_sandbox();
        assert!(queued.try_recv().is_err(), "no sandbox, nothing to clean");

        app.sandbox = Some(Sandbox::at(root.path(), false));
        app.clean_sandbox();
        let Ok(Job::CleanSandbox { open }) = queued.try_recv() else {
            panic!("the first pass is due at once");
        };
        assert_eq!(
            open,
            ["/interaction-fixture/main", "/interaction-fixture/other"].map(PathBuf::from)
        );
        app.sandbox_due = Instant::now();
        app.clean_sandbox();
        assert!(queued.try_recv().is_err(), "one pass at a time");

        // A pass that removed nothing says nothing, and asks for no frame.
        let nothing = sandbox::CleanReport {
            errors: vec!["unmarked-0123456789abcdef01234567: no marker".into()],
            ..sandbox::CleanReport::default()
        };
        assert!(!app.handle(Event::SandboxCleaned(Ok(nothing))).unwrap());
        assert!(app.alert.is_none());
        app.clean_sandbox();
        assert!(matches!(queued.try_recv(), Ok(Job::CleanSandbox { .. })));

        app.handle(Event::SandboxCleaned(Ok(sandbox::CleanReport {
            removed_bytes: 2_469_606_195,
            removed_workspaces: 2,
            removed_entries: 5,
            errors: Vec::new(),
        })))
        .unwrap();
        assert!(app.alert.is_none());

        // The next pass is a day away.
        app.clean_sandbox();
        assert!(queued.try_recv().is_err());
        assert!(app.sandbox_due > Instant::now() + App::SANDBOX_INTERVAL - Duration::from_secs(60));

        // A sandbox that cannot be read is an actionable failure.
        app.alert = None;
        app.handle(Event::SandboxCleaned(Err(
            "Sandbox /var/tmp/crit-u could not be cleaned: Permission denied (os error 13)".into(),
        )))
        .unwrap();
        assert!(app.alert.is_some());
        assert!(!app.sandbox_cleaning);
    }

    fn picker(base: &Path) -> ProjectPicker {
        let (tx, _rx) = mpsc::sync_channel(1);
        ProjectPicker::new(base.to_path_buf(), &tx, 0).unwrap()
    }

    #[test]
    fn startup_terminal_and_detected_projects_are_distinct_choices() {
        let directory = tempfile::tempdir().unwrap();
        let mut picker = picker(directory.path());
        picker.terminal_path = Some(directory.path().to_path_buf());
        let project = directory.path().join("project");
        picker.set_projects(vec![project.clone()]);
        assert!(picker.shows_terminal());
        assert!(matches!(
            picker
                .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap(),
            Some(ProjectSelection::Terminal)
        ));
        let _ = picker
            .key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .unwrap();
        assert!(matches!(
            picker
                .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap(),
            Some(ProjectSelection::Folder(path)) if path == project
        ));
    }

    #[test]
    fn terminal_projects_have_no_git_metadata_and_distinct_folder_identity() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let project = Project::terminal(first.path()).unwrap();
        assert!(project.repository.is_none());
        assert_eq!(project.path(), first.path().canonicalize().unwrap());
        assert!(project.workspaces[0].tree.branch.is_empty());
        assert!(project.workspaces[0].tree.head.is_empty());
        assert!(!first.path().join(".git").exists());
        assert!(project.same_project(&Project::terminal(first.path()).unwrap()));
        assert!(!project.same_project(&Project::terminal(second.path()).unwrap()));
    }

    #[test]
    fn restoring_a_terminal_inside_a_checkout_keeps_its_folder_and_project_type() {
        let repo = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(repo.path())
                .status()
                .unwrap()
                .success()
        );
        let folder = repo.path().join("subfolder");
        std::fs::create_dir(&folder).unwrap();
        let (mut app, _jobs, _events) = interaction_app();
        app.project = Project::terminal(&folder).unwrap();
        app.saved_projects.clear();
        let saved = app.snapshot();
        let restored = restore_project(
            &saved.projects[0],
            None,
            &Settings::default(),
            &mut Ok(integration::OpencodeChats::default()),
            &mut |_, _, _| unreachable!(),
            &mut Vec::new(),
            &mut LinkIds::new(),
        )
        .unwrap();
        assert!(restored.repository.is_none());
        assert_eq!(restored.path(), folder.canonicalize().unwrap());
    }

    fn fixture_git(directory: &Path, args: &[&str]) {
        worktree::checked(
            worktree::git(directory).args(args),
            "prepare test worktrees",
        )
        .unwrap();
    }

    fn fixture_commit(directory: &Path, message: &str) {
        fixture_git(
            directory,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "commit.gpgSign=false",
                "commit",
                "--allow-empty",
                "-qm",
                message,
            ],
        );
    }

    fn restore_repository() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("main");
        std::fs::create_dir(&root).unwrap();
        fixture_git(&root, &["init", "-q", "-b", "main"]);
        fixture_commit(&root, "initial");
        (temp, root)
    }

    fn saved_shell() -> restore::SavedSession {
        restore::SavedSession {
            kind: "shell".into(),
            resume: None,
            label: None,
            job: None,
            cwd: None,
        }
    }

    fn saved_checkouts(paths: &[PathBuf]) -> restore::SavedProject {
        serde_json::from_value(serde_json::json!({
            "workspaces": paths.iter().map(|path| serde_json::json!({
                "path": path, "source": null, "sessions": [], "selected": 0
            })).collect::<Vec<_>>(),
            "active": 0, "secondary": null, "focus_secondary": false, "layout": "full"
        }))
        .unwrap()
    }

    #[test]
    fn restore_reopens_many_checkouts_from_the_first_linked_root() {
        let (_temp, main) = restore_repository();
        let directory = main.parent().unwrap();
        let mut paths = Vec::new();
        for n in 1..24 {
            let path = directory.join(format!("linked-{n}"));
            fixture_git(
                &main,
                &["worktree", "add", "-q", "--detach", path.to_str().unwrap()],
            );
            paths.push(path);
        }
        paths.push(main.clone());
        let mut saved = saved_checkouts(&paths);
        let alias = directory.join("old-name");
        let sub = paths[0].join("subfolder");
        std::fs::create_dir(&sub).unwrap();
        std::os::unix::fs::symlink(sub, &alias).unwrap();
        saved.workspaces[0].path = alias;
        let mut skipped = Vec::new();
        let project = restore_project(
            &saved,
            None,
            &Settings::default(),
            &mut Ok(Default::default()),
            &mut |_, _, _| unreachable!(),
            &mut skipped,
            &mut LinkIds::new(),
        )
        .unwrap();
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(project.path(), paths[0]);
        assert_eq!(project.name, "main");
        assert_eq!(project.trees.len(), paths.len());
        assert!(project.workspaces.iter().map(|w| &w.tree.path).eq(&paths));
    }

    #[test]
    fn restore_refreshes_checkout_metadata_before_display_and_keeps_launched_paths() {
        let (_temp, main) = restore_repository();
        let directory = main.parent().unwrap();
        let first = directory.join("first");
        let next = directory.join("next");
        let moved = directory.join("moved");
        fixture_git(
            &main,
            &["worktree", "add", "-q", "-b", "initial", "../first"],
        );
        fixture_git(&main, &["worktree", "add", "-q", "--detach", "../next"]);
        let mut saved = saved_checkouts(&[first.clone(), next.clone()]);
        for workspace in &mut saved.workspaces {
            workspace.sessions.push(saved_shell());
        }
        let (app, _jobs, _events) = interaction_app();
        let mut skipped = Vec::new();
        let project = restore_project(
            &saved,
            None,
            &Settings::default(),
            &mut Ok(Default::default()),
            &mut |_, _, cwd| {
                if cwd == first {
                    fixture_git(&next, &["switch", "-c", "changed"]);
                    fixture_commit(&next, "changed during startup");
                    fixture_git(&main, &["worktree", "lock", "../next"]);
                    Ok(sleeping_session(&app, cwd, 1))
                } else {
                    assert_eq!(cwd, next);
                    fixture_git(&main, &["worktree", "move", "../first", "../moved"]);
                    Ok(sleeping_session(&app, cwd, 2))
                }
            },
            &mut skipped,
            &mut LinkIds::new(),
        )
        .unwrap();
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(project.path(), first);
        assert_eq!(project.workspaces[0].tree.path, first);
        let current = &project.workspaces[1].tree;
        assert_eq!(current.path, next);
        assert_eq!(current.branch, "changed");
        assert_ne!(current.head, project.workspaces[0].tree.head);
        assert!(current.locked);
        let live = worktree::list(project.repository.as_ref().unwrap()).unwrap();
        assert!(live.contains(current));
        assert!(live.iter().any(|tree| tree.path == moved));
        assert_eq!(project.trees, live);
    }

    #[test]
    fn restore_refreshes_nested_worktree_changes_and_skips_replaced_folders() {
        let (_temp, main) = restore_repository();
        let directory = main.parent().unwrap();
        let linked = directory.join("linked");
        let retired = main.join("retired");
        let new = main.join("new");
        let foreign = main.join("foreign");
        let old = directory.join("old");
        let moved = directory.join("moved");
        for path in [&linked, &retired, &foreign, &old] {
            fixture_git(
                &main,
                &["worktree", "add", "-q", "--detach", path.to_str().unwrap()],
            );
        }
        let missing = directory.join("missing");
        let mut saved = saved_checkouts(&[
            missing.clone(),
            linked.clone(),
            retired.clone(),
            new.clone(),
            foreign.clone(),
            old.clone(),
            moved.clone(),
        ]);
        for index in [1, 2] {
            saved.workspaces[index].sessions.push(saved_shell());
        }
        saved.active = 3;
        saved.secondary = Some(1);
        saved.focus_secondary = true;
        saved.layout = restore::SavedLayout::Vertical;
        let (app, _jobs, _events) = interaction_app();
        let mut skipped = Vec::new();
        let project = restore_project(
            &saved,
            None,
            &Settings::default(),
            &mut Ok(Default::default()),
            &mut |_, _, cwd| {
                if cwd == linked {
                    fixture_git(&main, &["worktree", "remove", "retired"]);
                    std::fs::create_dir(&retired).unwrap();
                    fixture_git(&main, &["worktree", "remove", "foreign"]);
                    fixture_git(&main, &["init", "-q", "foreign"]);
                    fixture_git(&main, &["worktree", "move", "../old", "../moved"]);
                } else {
                    assert_eq!(cwd, main);
                    fixture_git(&main, &["worktree", "add", "-q", "--detach", "new"]);
                }
                Ok(sleeping_session(
                    &app,
                    cwd,
                    if cwd == linked { 1 } else { 2 },
                ))
            },
            &mut skipped,
            &mut LinkIds::new(),
        )
        .unwrap();
        assert_eq!(project.path(), linked);
        assert_eq!(project.name, "main");
        assert!(
            project
                .workspaces
                .iter()
                .map(|w| &w.tree.path)
                .eq([&linked, &main, &new, &moved])
        );
        assert_eq!(project.active, 2);
        assert_eq!(project.secondary, Some(0));
        assert!(project.focus_secondary);
        assert_eq!(project.layout, LayoutMode::Vertical);
        assert_eq!(skipped.len(), 3, "{skipped:?}");
        assert!(skipped[0].starts_with(&format!("{}: resolve folder", missing.display())));
        assert_eq!(
            skipped[1],
            format!("{}: no longer part of main", foreign.display())
        );
        assert!(skipped[2].starts_with(&format!("{}: resolve folder", old.display())));
    }

    #[test]
    fn bare_repository_projects_are_named_after_their_folder() {
        for (main_tree, common_dir, name) in [
            ("/x/myapp/.bare", "/x/myapp/.bare", "myapp"),
            ("/x/app.git", "/x/app.git", "app"),
            ("/x/repo", "/x/repo/.git", "repo"),
        ] {
            assert_eq!(
                project_name(Path::new(main_tree), Path::new(common_dir)),
                name
            );
        }
    }

    #[test]
    fn plain_folders_open_as_terminal_tabs_named_after_the_folder() {
        let parent = tempfile::tempdir().unwrap();
        let home = parent.path().join("jyq");
        std::fs::create_dir(&home).unwrap();
        let project = Project::open(&home).unwrap();
        assert!(project.repository.is_none());
        assert_eq!(project.name, "jyq");
        assert_eq!(project.path(), home.canonicalize().unwrap());
        assert!(!home.join(".git").exists());

        // Opening the same folder again lands on the existing tab, not a duplicate.
        let (tx, _events) = mpsc::sync_channel(8);
        let (jobs, _queued) = mpsc::sync_channel(8);
        let mut app = App {
            split_dividers: Vec::new(),
            split_drag: None,
            project: Project::terminal(parent.path()).unwrap(),
            saved_projects: Vec::new(),
            checks: Vec::new(),
            unsaved_window: false,
            native_keys: false,
            overview_sidebar: false,
            overview_sizes: Default::default(),
            remote_jobs: Vec::new(),
            link: None,
            link_ids: LinkIds::new(),
            link_requests: HashMap::new(),
            link_transfers: HashMap::new(),
            link_opens: HashMap::new(),
            resource_width: None,
            background_agents: false,
            modal: None,
            alert: None,
            panes: Vec::new(),
            next_panes: Vec::new(),
            visible_sessions: Vec::new(),
            scroll_drag: None,
            mouse_capture: None,
            selection: None,
            tab_hits: Vec::new(),
            chat_strip: ChatStrip::default(),
            tab_views: Vec::new(),
            tab_motion: Default::default(),
            window_colors: None,
            colors_pending: false,
            chrome_hits: Vec::new(),
            zoomed: false,
            worktree_pane: None,
            worktree_hits: Vec::new(),
            worktree_area: None,
            resources_drag: false,
            dialogs: Default::default(),
            interaction_visible: true,
            window_focused: true,
            should_quit: false,
            settings: Settings::default(),
            settings_path: PathBuf::from("/crit-test-fixture/settings.json"),
            tool_dialog: None,
            agent_override: Some(AgentKind::Shell),
            next_session: 1,
            next_request: 1,
            pending_creations: VecDeque::new(),
            pending_removals: HashMap::new(),
            service_jobs: HashSet::new(),
            state_dirty: false,
            last_saved: None,
            metadata_pending: false,
            metadata_checked: Instant::now() - App::METADATA_INTERVAL,
            socket: parent.path().join("agent.sock"),
            tx,
            jobs,
            clipboard: Default::default(),
            outer_keys: OuterKeys::None,
            sandbox: None,
            sandbox_cleaning: false,
            sandbox_due: Instant::now(),
        };
        app.open_project(project, None, false).unwrap();
        assert_eq!(app.project.name, "jyq");
        assert_eq!(app.saved_projects.len(), 1);
        app.open_project(Project::open(&home).unwrap(), None, false)
            .unwrap();
        assert_eq!(app.project.name, "jyq");
        assert_eq!(app.project.workspaces.len(), 1);
        assert_eq!(app.saved_projects.len(), 1);
    }

    #[test]
    fn terminal_workspace_guards_git_actions_and_keeps_launcher_available() {
        let directory = tempfile::tempdir().unwrap();
        let (tx, _events) = mpsc::sync_channel(8);
        let (jobs, queued) = mpsc::sync_channel(8);
        let mut app = App {
            split_dividers: Vec::new(),
            split_drag: None,
            project: Project::terminal(directory.path()).unwrap(),
            saved_projects: Vec::new(),
            checks: Vec::new(),
            unsaved_window: false,
            native_keys: false,
            overview_sidebar: false,
            overview_sizes: Default::default(),
            remote_jobs: Vec::new(),
            link: None,
            link_ids: LinkIds::new(),
            link_requests: HashMap::new(),
            link_transfers: HashMap::new(),
            link_opens: HashMap::new(),
            resource_width: None,
            background_agents: false,
            modal: None,
            alert: None,
            panes: Vec::new(),
            next_panes: Vec::new(),
            visible_sessions: Vec::new(),
            scroll_drag: None,
            mouse_capture: None,
            selection: None,
            tab_hits: Vec::new(),
            chat_strip: ChatStrip::default(),
            tab_views: Vec::new(),
            tab_motion: Default::default(),
            window_colors: None,
            colors_pending: false,
            chrome_hits: Vec::new(),
            zoomed: false,
            worktree_pane: None,
            worktree_hits: Vec::new(),
            worktree_area: None,
            resources_drag: false,
            dialogs: Default::default(),
            interaction_visible: true,
            window_focused: true,
            should_quit: false,
            settings: Settings::default(),
            settings_path: PathBuf::from("/crit-test-fixture/settings.json"),
            tool_dialog: None,
            agent_override: Some(AgentKind::Omp),
            next_session: 1,
            next_request: 1,
            pending_creations: VecDeque::new(),
            pending_removals: HashMap::new(),
            service_jobs: HashSet::new(),
            state_dirty: false,
            last_saved: None,
            metadata_pending: false,
            metadata_checked: Instant::now() - App::METADATA_INTERVAL,
            socket: directory.path().join("agent.sock"),
            tx,
            jobs,
            clipboard: Default::default(),
            outer_keys: OuterKeys::None,
            sandbox: None,
            sandbox_cleaning: false,
            sandbox_due: Instant::now(),
        };
        for command in [
            IntentCommand::OpenWorktree,
            IntentCommand::NewWorktree,
            IntentCommand::RequestCheck,
            IntentCommand::ReleaseCheck,
            IntentCommand::RebuildCheck,
            IntentCommand::CheckStatus,
            IntentCommand::CheckLogs,
            IntentCommand::Preview,
            IntentCommand::RemoveWorktree,
        ] {
            assert!(
                app.run_command(command)
                    .unwrap_err()
                    .to_string()
                    .contains("Open a Git project")
            );
        }
        assert!(app.check(0, CheckOperation::Status).is_err());
        assert!(
            app.execute_intent(
                Plan::CreateWorktree {
                    branch: "feature".into(),
                    base: None,
                    agent: None,
                },
                &[]
            )
            .is_err()
        );
        assert!(queued.try_recv().is_err());

        assert!(!directory.path().join(".git").exists());

        app.open_intent().unwrap();
        assert!(matches!(
            queued.recv().unwrap(),
            Job::IntentTargets {
                repository: None,
                ..
            }
        ));
        let Some(Modal::Intent(dialog)) = app.modal.as_ref() else {
            panic!("expected launcher");
        };
        assert_eq!(dialog.context["active_project"]["is_git"], false);
        assert!(dialog.context["active_project"]["common_dir"].is_null());
        assert!(dialog.context["focused_worktree"]["branch"].is_null());
        app.run_command(IntentCommand::OpenProject).unwrap();
        assert!(matches!(app.modal, Some(Modal::OpenProject(_))));
        assert!(matches!(queued.recv().unwrap(), Job::Projects { .. }));
    }

    #[test]
    fn viewing_a_tab_acknowledges_completion_without_changing_agent_status() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        for id in 1..=2 {
            let mut session = sleeping_session(&app, directory.path(), id);
            session.kind = "omp".into();
            session.state = AgentState::Unknown;
            session.resume = Some(format!("chat-{id}"));
            app.project.workspaces[id as usize - 1]
                .sessions
                .push(session);
        }
        // Exercise a completion in another project, not just another tab of this one.
        let mut other = Project::terminal(directory.path()).unwrap();
        other.name = "second".into();
        other.order = 1;
        other.workspaces = app.project.workspaces.split_off(1);
        app.saved_projects.push(other);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        let draw = |app: &mut App, terminal: &mut Terminal<ratatui::backend::TestBackend>| {
            terminal
                .draw(|frame| {
                    ui::draw(frame, app);
                })
                .unwrap();
        };
        let update = |id, state| {
            Event::Agent(
                integration::AgentUpdate {
                    session: id,
                    state,
                    message: None,
                    resume: integration::ResumeUpdate::Unknown,
                },
                checks::monotonic_nanos(),
            )
        };
        let unread = |app: &App, id: u64| {
            std::iter::once(&app.project)
                .chain(app.saved_projects.iter())
                .flat_map(|project| &project.workspaces)
                .flat_map(|workspace| &workspace.sessions)
                .find(|session| session.id == id)
                .unwrap()
                .completed
        };
        for id in 1..=2 {
            app.handle(update(id, AgentState::Idle)).unwrap();
        }
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 1) && !unread(&app, 2));
        for id in 1..=2 {
            app.handle(update(id, AgentState::Working)).unwrap();
            app.handle(update(id, AgentState::Idle)).unwrap();
        }
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 1), "the visible tab is already read");
        assert!(
            unread(&app, 2),
            "a hidden project must retain its notification"
        );
        let hit = app
            .tab_hits
            .iter()
            .find(|hit| hit.project == Some(0) && hit.workspace == 0)
            .unwrap()
            .area;
        app.handle(mouse_event(MouseEventKind::Moved, hit.x, hit.y))
            .unwrap();
        draw(&mut app, &mut terminal);
        assert!(unread(&app, 2), "hovering is not reading");
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            hit.x,
            hit.y,
        ))
        .unwrap();
        assert_eq!(app.project.name, "second");
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 1) && !unread(&app, 2));
        assert_eq!(app.focused_session().unwrap().state, AgentState::Idle);
        assert_eq!(
            app.focused_session().unwrap().resume.as_deref(),
            Some("chat-2")
        );

        // A repeated idle report must not resurrect an acknowledged completion.
        app.handle(update(2, AgentState::Idle)).unwrap();
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 2));
        // Keyboard selection acknowledges only the tab it selects.
        app.action(Action::PreviousWorktree).unwrap();
        assert_eq!(app.project.name, "fixture");
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 1) && !unread(&app, 2));
        // A turn finishing in the tab being viewed is read without requiring another click.
        app.handle(update(1, AgentState::Working)).unwrap();
        app.handle(update(1, AgentState::Idle)).unwrap();
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 1));
        let hit = app
            .tab_hits
            .iter()
            .find(|hit| hit.project.is_none() && hit.workspace == 0)
            .unwrap()
            .area;
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            hit.x,
            hit.y,
        ))
        .unwrap();
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 1));
        app.handle(update(1, AgentState::Blocked)).unwrap();
        draw(&mut app, &mut terminal);
        assert_eq!(app.focused_session().unwrap().state, AgentState::Blocked);
        app.handle(update(1, AgentState::Idle)).unwrap();
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 1));

        // An unfocused window or an overlay is not a view of the completed answer.
        for hidden_by in 0..3 {
            match hidden_by {
                0 => app.window_focused = false,
                1 => app.show_error("unrelated warning"),
                _ => app.modal = Some(Modal::Confirm(Confirm::Quit(Default::default()))),
            }
            app.handle(update(1, AgentState::Working)).unwrap();
            app.handle(update(1, AgentState::Idle)).unwrap();
            draw(&mut app, &mut terminal);
            assert!(unread(&app, 1), "hidden_by={hidden_by}");
            app.alert = None;
            app.modal = None;
            app.handle(focus_event(true)).unwrap();
            draw(&mut app, &mut terminal);
            assert!(!unread(&app, 1));
        }

        // Both panes of a split are viewed; the peer of a collapsed split is not.
        let peer = app.saved_projects[0].workspaces.remove(0);
        app.project.workspaces.push(peer);
        app.workspace_changed();
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary = Some(1);
        for id in 1..=2 {
            app.handle(update(id, AgentState::Working)).unwrap();
            app.handle(update(id, AgentState::Idle)).unwrap();
        }
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 1) && !unread(&app, 2));
        for id in 1..=2 {
            app.handle(update(id, AgentState::Working)).unwrap();
            app.handle(update(id, AgentState::Idle)).unwrap();
        }
        let mut narrow = Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
        draw(&mut app, &mut narrow);
        assert!(!unread(&app, 1));
        assert!(unread(&app, 2));

        // A shared workspace only acknowledges the sessions actually visible in its panes.
        let peer = app.project.workspaces[1].sessions.remove(0);
        app.project.workspaces[0].sessions.push(peer);
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(1);
        draw(&mut app, &mut narrow);
        assert!(unread(&app, 2));
        draw(&mut app, &mut terminal);
        assert!(!unread(&app, 2));
    }

    #[test]
    fn tab_divider_spans_the_window_and_shares_the_baseline_in_short_terminals() {
        let (mut app, _queued, _events) = interaction_app();
        for height in [10, 23, 24, 40] {
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(80, height)).unwrap();
            draw_frame(&mut app, &mut terminal);
            let buffer = terminal.backend().buffer();
            let short = height < 24;
            for x in 0..80 {
                assert_eq!(
                    buffer[(x, 0)]
                        .modifier
                        .contains(ratatui::style::Modifier::UNDERLINED),
                    short,
                );
                if !short {
                    assert_eq!(buffer[(x, 1)].symbol(), "─");
                }
            }
            assert_eq!(app.panes[0].area.y, if short { 1 } else { 2 });
        }
    }

    #[test]
    fn tab_activity_continues_after_focus_loss_and_sleeps_when_idle() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        // A working agent, and one waiting for a decision behind a label too long to fit.
        for (workspace, id, state) in [(0, 1, AgentState::Working), (1, 2, AgentState::Blocked)] {
            let mut session = sleeping_session(&app, directory.path(), id);
            session.state = state;
            app.project.workspaces[workspace].sessions.push(session);
        }
        app.project.workspaces[1].tree.branch = "fix-juror-ranker-silent-fallback-and-retry".into();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        let mut draw = |app: &mut App| {
            let mut tick = None;
            terminal
                .draw(|frame| {
                    tick = ui::draw(frame, app);
                })
                .unwrap();
            (screen_row(&terminal, 0), tick)
        };
        assert!(draw(&mut app).1.is_some());
        assert!(app.handle(focus_event(false)).unwrap());
        let (first, tick) = draw(&mut app);
        assert!(tick.is_some_and(|t| t <= Duration::from_millis(125)));
        let deadline = Instant::now() + Duration::from_secs(2);
        while draw(&mut app).0 == first {
            assert!(
                Instant::now() < deadline,
                "tab spinner stalled in the background"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        for workspace in &mut app.project.workspaces {
            workspace.sessions[0].state = AgentState::Idle;
        }
        assert!(draw(&mut app).1.is_none());
        assert!(app.handle(focus_event(true)).unwrap());
    }

    #[test]
    fn terminal_split_stays_with_its_sessions_across_tab_navigation() {
        let directory = tempfile::tempdir().unwrap();
        for layout in [LayoutMode::Vertical, LayoutMode::Horizontal] {
            let (mut app, queued, _events) = interaction_app();
            for id in 1..=4 {
                let session = sleeping_session(&app, directory.path(), id);
                app.project.workspaces[usize::from(id == 4)]
                    .sessions
                    .push(session);
            }
            app.project.layout = layout;
            app.project.secondary = Some(0);
            app.project.secondary_session = Some(1);
            app.project.split_ratio = 6_000;
            for focused_secondary in [false, true] {
                app.project.focus_secondary = focused_secondary;
                for (workspace, session, id) in [(0, 2, 3), (1, 0, 4)] {
                    app.focus_tab(None, workspace, Some(session)).unwrap();
                    assert_eq!(app.project.layout, LayoutMode::Full);
                    assert_eq!(app.focused_session().unwrap().id, id);
                    for member in [0, 1] {
                        app.focus_tab(None, 0, Some(member)).unwrap();
                        assert_eq!(app.project.layout, layout);
                        assert_eq!(app.project.active, 0);
                        assert_eq!(app.project.secondary, Some(0));
                        assert_eq!(app.project.workspaces[0].selected, 0);
                        assert_eq!(app.project.secondary_session, Some(1));
                        assert_eq!(app.project.focus_secondary, member == 1);
                        assert_eq!(app.project.split_ratio, 6_000);
                    }
                }
            }
            assert!(queued.try_recv().is_err());
        }
    }

    #[test]
    fn independent_views_in_the_same_checkout_are_labeled_and_directly_selectable() {
        let (mut app, _queued, _events) = interaction_app();
        app.window_colors = Some(kitty::WindowColors {
            foreground: [224; 3],
            background: [32; 3],
        });
        let directory = tempfile::tempdir().unwrap();
        app.project.workspaces.truncate(1);
        app.project.name = "crit".into();
        app.project.workspaces[0].tree.branch = "main".into();
        for (id, kind) in [(1, "omp"), (2, "codex"), (3, "codex")] {
            let mut session = sleeping_session(&app, directory.path(), id);
            session.kind = kind.into();
            app.project.workspaces[0].sessions.push(session);
        }
        for (width, desktop) in [(110, false), (30, false), (110, true), (30, true)] {
            let mut term = Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            app.action(Action::FocusSession(0)).unwrap();
            for destination in [2, 1, 0] {
                term.draw(|f| {
                    ui::draw_window(f, &mut app, desktop);
                })
                .unwrap();
                assert_eq!(
                    app.tab_views
                        .iter()
                        .map(|v| v.title.as_str())
                        .collect::<Vec<_>>(),
                    ["crit · omp", "crit · codex #2", "crit · codex #3"]
                );
                assert_eq!(
                    app.tab_views
                        .iter()
                        .map(WorkspaceView::caption)
                        .collect::<Vec<_>>(),
                    ["omp", "codex #2", "codex #3"]
                );
                assert_eq!(app.tab_hits.iter().filter(|hit| hit.active).count(), 1);
                for _ in 0..3 {
                    let hit = app
                        .tab_hits
                        .iter()
                        .find(|hit| hit.view == destination)
                        .or_else(|| {
                            app.tab_hits.iter().find(|hit| {
                                hit.overflow.is_some_and(|(before, _)| {
                                    before == (destination < app.focused_session_index())
                                })
                            })
                        })
                        .unwrap();
                    let (area, exact) = (hit.area, hit.view == destination);
                    app.handle(mouse_event(
                        MouseEventKind::Down(MouseButton::Left),
                        area.x + 1,
                        area.y,
                    ))
                    .unwrap();
                    term.draw(|f| {
                        ui::draw_window(f, &mut app, desktop);
                    })
                    .unwrap();
                    if exact {
                        break;
                    }
                }
                if !desktop {
                    use ratatui::style::Color;
                    assert!(screen_row(&term, 0).contains(app.tab_views[destination].label()));
                    let active_area = app.tab_hits.iter().find(|hit| hit.active).unwrap().area;
                    let monochrome = crossterm::style::Colored::ansi_color_disabled_memoized();
                    let buffer = term.backend().buffer();
                    let marker = &buffer[(active_area.x, 0)];
                    assert_eq!(marker.symbol(), "▎");
                    let mut passed_highlight = false;
                    for x in 0..width {
                        let bg = buffer[(x, 0)].bg;
                        if monochrome || !active_area.contains((x, 0).into()) {
                            assert_eq!(bg, Color::Reset, "column {x}");
                        } else if bg == Color::Reset {
                            passed_highlight = true;
                        } else {
                            assert!(!passed_highlight, "highlight resumes at column {x}");
                        }
                    }
                }
                assert_eq!(app.focused_session().unwrap().id, destination as u64 + 1);
            }
        }
        app.project.name = "a-very-long-path-to-the-crit-project".into();
        app.workspace_changed();
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        draw_frame(&mut app, &mut term);
        let labels = app
            .tab_views
            .iter()
            .map(WorkspaceView::label)
            .collect::<HashSet<_>>();
        assert_eq!(labels.len(), 3);
        assert!(
            labels
                .iter()
                .all(|label| screen_row(&term, 0).contains(*label))
        );
        assert!(labels.iter().any(|label| label.ends_with("codex #3")));

        let mut second = Project::terminal(directory.path()).unwrap();
        second.order = 1;
        second.name = "topic".into();
        for (id, kind) in [(4, "omp"), (5, "claude")] {
            let mut session = sleeping_session(&app, directory.path(), id);
            session.kind = kind.into();
            second.workspaces[0].sessions.push(session);
        }
        app.saved_projects.push(second);
        app.workspace_changed();
        draw_frame(&mut app, &mut term);
        assert_eq!(
            app.tab_views
                .iter()
                .map(WorkspaceView::caption)
                .collect::<Vec<_>>(),
            [
                "a-very-long-path-to-the-crit-project · omp",
                "codex #2",
                "codex #3",
                "topic · omp",
                "claude"
            ]
        );
    }

    #[test]
    fn workspace_click_restores_the_secondary_pane_and_identifies_duplicate_folders() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        app.project = Project::terminal(directory.path()).unwrap();
        let tree = app.project.workspaces[0].tree.clone();
        app.project.workspaces.push(Workspace::new(tree));
        for (id, workspace) in [(1, 0), (2, 0), (3, 1)] {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[workspace].sessions.push(session);
        }
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(1);
        app.project.focus_secondary = true;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        for (workspace, id) in [(0, 2), (1, 3), (0, 2)] {
            draw_frame(&mut app, &mut terminal);
            assert_eq!(app.tab_hits.len(), 2);
            assert_ne!(app.tab_views[0].title, app.tab_views[1].title);
            let tab = app
                .tab_hits
                .iter()
                .find(|hit| hit.workspace == workspace)
                .unwrap()
                .area;
            app.handle(mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                tab.x,
                tab.y,
            ))
            .unwrap();
            assert_eq!(app.focused_session().unwrap().id, id);
        }
        assert!(app.project.focus_secondary);
    }

    #[test]
    fn keyboard_cycles_sessions_and_workspace_tabs_restore_focus_without_restarting() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = interaction_app();
        app.project.workspaces.truncate(1);
        let mut other = Project::terminal(directory.path()).unwrap();
        other.order = 1;
        other.name = "second".into();
        for id in 1..=4 {
            let session = sleeping_session(&app, directory.path(), id);
            if id <= 2 {
                app.project.workspaces[0].sessions.push(session);
            } else {
                other.workspaces[0].sessions.push(session);
            }
        }
        app.saved_projects.push(other);
        assert_eq!(
            app.tabs().collect::<Vec<_>>(),
            [
                (None, 0, Some(0)),
                (None, 0, Some(1)),
                (Some(0), 0, Some(0)),
                (Some(0), 0, Some(1))
            ]
        );
        let identities: Vec<_> = (1..=4)
            .map(|id| {
                let (slot, workspace, session) = app.find_session(id).unwrap();
                let session = &app.project_mut(slot).workspaces[workspace].sessions[session];
                (id, session.pid(), session.parser.clone())
            })
            .collect();
        let next_session = app.next_session;
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(1);
        app.project.focus_secondary = true;
        // Start at the exact secondary session, not Workspace::selected.
        for (action, id) in [
            (Action::NextWorktree, 3),
            (Action::NextWorktree, 4),
            (Action::NextWorktree, 1),
            (Action::NextWorktree, 2),
            (Action::PreviousWorktree, 1),
            (Action::PreviousWorktree, 4),
        ] {
            app.action(action).unwrap();
            assert_eq!(app.focused_session().unwrap().id, id);
            assert_eq!(
                project_slots(&app.project, &app.saved_projects)
                    .map(|(_, project)| project.order)
                    .collect::<Vec<_>>(),
                [0, 1]
            );
        }
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(200, 24)).unwrap();
        // The first project last had its primary split pane focused (id 1);
        // the second project last had its second session focused (id 4).
        for id in [1, 4, 3, 1, 4] {
            draw_frame(&mut app, &mut terminal);
            assert_eq!(app.tab_hits.len(), 3);
            let (slot, workspace, session) = app.find_session(id).unwrap();
            let hit = app
                .tab_hits
                .iter()
                .find(|hit| {
                    hit.project == slot
                        && hit.workspace == workspace
                        && app.tab_views[hit.view].contains(session)
                })
                .unwrap()
                .area;
            app.handle(mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                hit.x,
                hit.y,
            ))
            .unwrap();
            assert_eq!(app.focused_session().unwrap().id, id);
            if id == 1 {
                assert_eq!(app.project.layout, LayoutMode::Vertical);
                assert_eq!(app.project.secondary_session, Some(1));
                assert!(!app.project.focus_secondary);
            }
        }
        for (slot, workspace, session) in [
            (Some(99), 0, Some(0)),
            (Some(0), 99, Some(0)),
            (None, 0, Some(99)),
        ] {
            app.focus_tab(slot, workspace, session).unwrap();
            assert_eq!(app.focused_session().unwrap().id, 4);
        }
        for (id, pid, parser) in identities {
            let (slot, workspace, session) = app.find_session(id).unwrap();
            let session = &app.project_mut(slot).workspaces[workspace].sessions[session];
            assert_eq!(session.pid(), pid);
            assert!(Arc::ptr_eq(&session.parser, &parser));
        }
        assert_eq!(app.next_session, next_session);
        assert!(queued.try_recv().is_err());
    }

    #[test]
    fn offline_viewer_tabs_return_once_without_stealing_focus_or_replacing_the_pane() {
        let (mut app, _jobs, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        let peer = |reachable| link::PeerView {
            device: "1".repeat(32).parse().unwrap(),
            label: "Linux".into(),
            work: false,
            work_trusted: false,
            reachable,
            jobs: vec![],
        };
        let mut viewer = sleeping_session(&app, directory.path(), 42);
        viewer.kind = "remote".into();
        viewer.state = AgentState::Exited;
        viewer.label = Some("workbox @ Linux".into());
        viewer.remote_host = Some(crate::terminal::RemoteHost {
            listed_once: false,
            label: "Linux".into(),
            device: peer(true).device,
            job: "2".repeat(32).parse().unwrap(),
            reconnect_error: None,
        });
        viewer.parser.lock().process(b"crit: link refused");
        viewer.mark_output();
        let local = sleeping_session(&app, directory.path(), 21);
        app.project.workspaces.truncate(1);
        app.project.workspaces[0].sessions = vec![local, viewer];
        app.project.workspaces[0].selected = 1;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        app.set_link_peers(vec![peer(true)]);
        draw_frame(&mut app, &mut terminal);
        assert!(screen_row(&terminal, 0).contains("workbox @ Linux"));
        let next_id = app.next_session;
        app.set_link_peers(vec![peer(false)]);
        app.reconnect_focused_viewer().unwrap();
        assert!(app.maintain_link());
        assert_eq!(app.focused_session().unwrap().id, 21);
        for tiled in [false, true] {
            app.project.tiled = tiled;
            app.tab_views.clear();
            draw_frame(&mut app, &mut terminal);
            assert!(!screen_row(&terminal, 0).contains("Linux"));
            assert_eq!(app.tab_hits.len(), 1);
            assert_eq!(app.panes.len(), 1);
            assert_eq!(app.adjacent_tab(true), Some((None, 0, Some(0))));
        }
        app.project.tiled = false;
        app.set_link_peers(vec![peer(true)]);
        app.maintain_link();
        draw_frame(&mut app, &mut terminal);
        assert_eq!(
            screen_row(&terminal, 0).matches("workbox @ Linux").count(),
            1
        );
        assert_eq!(app.focused_session().unwrap().id, 21);
        let hit = app
            .tab_hits
            .iter()
            .find(|h| h.session == Some(1))
            .unwrap()
            .area;
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            hit.x + 1,
            hit.y,
        ))
        .unwrap();
        assert_eq!(app.focused_session().unwrap().id, 42);
        app.native_keys = true;
        for _ in 0..2 {
            app.handle(key_event(KeyCode::Char('r'))).unwrap();
        }
        draw_frame(&mut app, &mut terminal);
        let controls = app.panes[0].viewer_controls.unwrap();
        assert!(controls.reconnect.is_empty());
        assert!(screen_row(&terminal, controls.close.y).contains("Chat no longer listed"));
        assert!(
            screen_rows(&terminal)
                .iter()
                .any(|r| r.contains("crit: link refused"))
        );
        assert!(app.modal.is_none() && app.alert.is_none());
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            controls.close.x,
            controls.close.y,
        ))
        .unwrap();
        assert!(app.find_session(42).is_none() && app.find_session(21).is_some());
        assert_eq!(app.next_session, next_id);
        assert!(app.modal.is_none() && app.alert.is_none());
    }

    #[test]
    fn adjacent_tab_matches_the_display_order_in_both_directions() {
        let (mut app, _jobs, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        for id in 1..=3 {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[0].sessions.push(session);
        }
        for order in [1, 2, 3] {
            let mut other = Project::terminal(directory.path()).unwrap();
            other.order = order;
            app.saved_projects.push(other);
        }
        for order in [0, 2, 3, 1, 0] {
            if let Some(slot) = app.project_slot(order).unwrap() {
                app.swap_project(slot);
            }
            let tabs: Vec<_> = app.tabs().collect();
            for (position, &(slot, workspace, session)) in tabs.iter().enumerate() {
                if slot.is_some() {
                    continue;
                }
                app.project.active = workspace;
                app.project.workspaces[workspace].selected = session.unwrap_or(0);
                assert_eq!(
                    app.adjacent_tab(true),
                    Some(tabs[(position + 1) % tabs.len()])
                );
                assert_eq!(
                    app.adjacent_tab(false),
                    Some(tabs[(position + tabs.len() - 1) % tabs.len()])
                );
            }
            assert!(
                app.saved_projects
                    .windows(2)
                    .all(|pair| pair[0].order < pair[1].order)
            );
        }
    }

    #[test]
    fn tab_bar_lists_every_open_project_in_opening_order_and_tabs_wrap_across_them() {
        let (tx, _events) = mpsc::sync_channel(8);
        let (jobs, queued) = mpsc::sync_channel(8);
        let project = |name: &str, order: u64, branches: &[&str]| Project {
            custom_name: false,
            secondary_session: None,
            trees: Vec::new(),
            repository: None,
            name: name.into(),
            workspaces: branches
                .iter()
                .map(|branch| {
                    Workspace::new(Worktree {
                        id: format!("{name}:{branch}"),
                        path: PathBuf::from(format!("/{name}/{branch}")),
                        branch: (*branch).into(),
                        head: String::new(),
                        is_main: false,
                        locked: false,
                        bare: false,
                        prunable: false,
                    })
                })
                .collect(),
            active: 0,
            secondary: None,
            tiled: false,
            focus_secondary: false,
            layout: LayoutMode::Full,
            order,
            split_ratio: restore::default_split_ratio(),
            height_ratio: restore::default_split_ratio(),
            grid_sizes: Default::default(),
        };
        let mut app = App {
            split_dividers: Vec::new(),
            split_drag: None,
            project: project("alpha", 0, &["main", "dev"]),
            saved_projects: vec![project("beta", 1, &["main"])],
            checks: Vec::new(),
            unsaved_window: false,
            native_keys: false,
            overview_sidebar: false,
            overview_sizes: Default::default(),
            remote_jobs: Vec::new(),
            link: None,
            link_ids: LinkIds::new(),
            link_requests: HashMap::new(),
            link_transfers: HashMap::new(),
            link_opens: HashMap::new(),
            resource_width: None,
            background_agents: false,
            modal: None,
            alert: None,
            panes: Vec::new(),
            next_panes: Vec::new(),
            visible_sessions: Vec::new(),
            scroll_drag: None,
            mouse_capture: None,
            selection: None,
            tab_hits: Vec::new(),
            chat_strip: ChatStrip::default(),
            tab_views: Vec::new(),
            tab_motion: Default::default(),
            window_colors: None,
            colors_pending: false,
            chrome_hits: Vec::new(),
            zoomed: false,
            worktree_pane: None,
            worktree_hits: Vec::new(),
            worktree_area: None,
            resources_drag: false,
            dialogs: Default::default(),
            interaction_visible: true,
            window_focused: true,
            should_quit: false,
            settings: Settings::default(),
            settings_path: PathBuf::from("/crit-test-fixture/settings.json"),
            tool_dialog: None,
            agent_override: Some(AgentKind::Shell),
            next_session: 1,
            next_request: 1,
            pending_creations: VecDeque::new(),
            pending_removals: HashMap::new(),
            service_jobs: HashSet::new(),
            state_dirty: false,
            last_saved: None,
            metadata_pending: false,
            metadata_checked: Instant::now() - App::METADATA_INTERVAL,
            socket: PathBuf::from("/tabs-fixture/agent.sock"),
            tx,
            jobs,
            clipboard: Default::default(),
            outer_keys: OuterKeys::None,
            sandbox: None,
            sandbox_cleaning: false,
            sandbox_due: Instant::now(),
        };
        let names = |app: &App| {
            project_slots(&app.project, &app.saved_projects)
                .map(|(_, project)| project.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&app), ["alpha", "beta"]);
        assert_eq!(
            app.tabs().collect::<Vec<_>>(),
            [(None, 0, None), (None, 1, None), (Some(0), 0, None)]
        );

        // Ctrl+Tab from alpha's last tab lands on beta without reordering the bar.
        app.project.active = 1;
        app.action(Action::NextWorktree).unwrap();
        assert_eq!(app.project.name, "beta");
        assert_eq!(app.focused_index(), 0);
        assert_eq!(names(&app), ["alpha", "beta"]);
        assert_eq!(
            app.tabs().collect::<Vec<_>>(),
            [(Some(0), 0, None), (Some(0), 1, None), (None, 0, Some(0))]
        );
        app.action(Action::NextWorktree).unwrap();
        assert_eq!(
            (app.project.name.as_str(), app.focused_index()),
            ("alpha", 0)
        );
        app.action(Action::PreviousWorktree).unwrap();
        assert_eq!(
            (app.project.name.as_str(), app.focused_index()),
            ("beta", 0)
        );

        // The bar renders both projects; clicking another project's tab switches to it.
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(160, 24)).unwrap();
        let mut tick = None;
        terminal
            .draw(|frame| {
                tick = ui::draw(frame, &mut app);
            })
            .unwrap();
        let row: String = terminal.backend().buffer().content[..160]
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for expected in ["alpha ", "dev ", "beta "] {
            assert!(row.contains(expected), "{expected:?} missing from {row:?}");
        }
        assert_eq!(tick, None);
        // Background names hold still. A working background pane can still request a frame.
        app.saved_projects[0].workspaces[1].tree.branch =
            "fix-juror-ranker-silent-fallback-and-retry".into();
        app.tab_views.clear();
        terminal
            .draw(|frame| {
                tick = ui::draw(frame, &mut app);
            })
            .unwrap();
        assert_eq!(tick, None);
        app.saved_projects[0].workspaces[1].tree.branch = "dev".into();
        app.tab_views.clear();
        let directory = tempfile::tempdir().unwrap();
        let session = sleeping_session(&app, directory.path(), 1);
        app.saved_projects[0].workspaces[0].sessions.push(session);
        app.saved_projects[0].workspaces[0].sessions[0].state = AgentState::Working;
        terminal
            .draw(|frame| {
                tick = ui::draw(frame, &mut app);
            })
            .unwrap();
        assert!(
            tick.is_some_and(|tick| tick <= Duration::from_millis(125)),
            "{tick:?}"
        );
        app.saved_projects[0].workspaces[0].sessions.clear();
        let dev = app
            .tab_hits
            .iter()
            .find(|hit| hit.project == Some(0) && hit.workspace == 1)
            .map(|hit| hit.area)
            .expect("alpha's dev tab is clickable");
        let click = |column, row| {
            Event::Input(crossterm::event::Event::Mouse(
                crossterm::event::MouseEvent {
                    kind: crossterm::event::MouseEventKind::Down(
                        crossterm::event::MouseButton::Left,
                    ),
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            ))
        };
        app.handle(click(dev.x + 1, dev.y)).unwrap();
        assert_eq!(
            (app.project.name.as_str(), app.focused_index()),
            ("alpha", 1)
        );
        assert_eq!(names(&app), ["alpha", "beta"]);

        // The other project remains directly accessible by its workspace tab.
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let beta = app
            .tab_hits
            .iter()
            .find(|hit| hit.project == Some(0) && hit.workspace == 0)
            .map(|hit| hit.area)
            .expect("beta's name is clickable");
        app.handle(click(beta.x + 1, beta.y)).unwrap();
        assert_eq!(app.project.name, "beta");
        assert!(queued.try_recv().is_err());
    }

    #[test]
    fn intent_results_require_the_live_request_and_workspace_and_keep_confirmations() {
        let (tx, _events) = mpsc::sync_channel(8);
        let (jobs, queued) = mpsc::sync_channel(8);
        let root = PathBuf::from("/intent-fixture");
        let mut app = App {
            split_dividers: Vec::new(),
            split_drag: None,
            project: Project {
                custom_name: false,
                secondary_session: None,
                trees: Vec::new(),
                repository: Some(worktree::Repository {
                    root: root.clone(),
                    common_dir: root.join(".git"),
                }),
                name: "fixture".into(),
                workspaces: ["main", "other"]
                    .into_iter()
                    .map(|branch| {
                        Workspace::new(Worktree {
                            id: branch.into(),
                            path: root.join(branch),
                            branch: branch.into(),
                            head: String::new(),
                            is_main: branch == "main",
                            locked: false,
                            bare: false,
                            prunable: false,
                        })
                    })
                    .collect(),
                active: 0,
                secondary: None,
                tiled: false,
                focus_secondary: false,
                layout: LayoutMode::Full,
                order: 0,
                split_ratio: restore::default_split_ratio(),
                height_ratio: restore::default_split_ratio(),
                grid_sizes: Default::default(),
            },
            saved_projects: Vec::new(),
            checks: Vec::new(),
            unsaved_window: false,
            native_keys: false,
            overview_sidebar: false,
            overview_sizes: Default::default(),
            remote_jobs: Vec::new(),
            link: None,
            link_ids: LinkIds::new(),
            link_requests: HashMap::new(),
            link_transfers: HashMap::new(),
            link_opens: HashMap::new(),
            resource_width: None,
            background_agents: false,
            modal: None,
            alert: None,
            panes: Vec::new(),
            next_panes: Vec::new(),
            visible_sessions: Vec::new(),
            scroll_drag: None,
            mouse_capture: None,
            selection: None,
            tab_hits: Vec::new(),
            chat_strip: ChatStrip::default(),
            tab_views: Vec::new(),
            tab_motion: Default::default(),
            window_colors: None,
            colors_pending: false,
            chrome_hits: Vec::new(),
            zoomed: false,
            worktree_pane: None,
            worktree_hits: Vec::new(),
            worktree_area: None,
            resources_drag: false,
            dialogs: Default::default(),
            interaction_visible: true,
            window_focused: true,
            should_quit: false,
            settings: Settings::default(),
            settings_path: PathBuf::from("/crit-test-fixture/settings.json"),
            tool_dialog: None,
            agent_override: Some(AgentKind::Shell),
            next_session: 1,
            next_request: 1,
            pending_creations: VecDeque::new(),
            pending_removals: HashMap::new(),
            service_jobs: HashSet::new(),
            state_dirty: false,
            last_saved: None,
            metadata_pending: false,
            metadata_checked: Instant::now() - App::METADATA_INTERVAL,
            socket: root.join("agent.sock"),
            tx,
            jobs,
            clipboard: Default::default(),
            outer_keys: OuterKeys::None,
            sandbox: None,
            sandbox_cleaning: false,
            sandbox_due: Instant::now(),
        };
        let dialog = |request, id: &str| {
            Modal::Intent(IntentDialog {
                input: "Create a branch named login-fix".into(),
                error: None,
                loading: false,
                pending: true,
                ask_enabled: true,
                stale: false,
                worker: None,
                request,
                submitted: false,
                targets: Vec::new(),
                context: Arc::new(
                    serde_json::json!({"focused_worktree": {"id": id}, "targets": []}),
                ),
                conversation: Arc::new(Vec::new()),
                cancel: Arc::new(AtomicBool::new(false)),
            })
        };
        let create = |request| Event::IntentResolved {
            request,
            result: Ok(Plan::CreateWorktree {
                branch: "login-fix".into(),
                base: None,
                agent: None,
            }),
        };
        app.modal = Some(dialog(2, "main"));
        assert!(!app.handle(create(1)).unwrap());
        assert!(
            matches!(&app.modal, Some(Modal::Intent(dialog)) if dialog.request == 2 && dialog.pending)
        );
        assert!(queued.try_recv().is_err());

        // A background operation may change focus while the model is answering.
        app.project.active = 1;
        assert!(app.handle(create(2)).unwrap());
        assert!(
            matches!(&app.modal, Some(Modal::Intent(dialog)) if dialog.stale && !dialog.pending)
        );
        assert!(queued.try_recv().is_err());

        app.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert!(!app.handle(create(2)).unwrap());
        assert!(app.modal.is_none());
        assert!(queued.try_recv().is_err());

        app.modal = Some(dialog(3, "other"));
        app.handle(Event::IntentResolved {
            request: 3,
            result: Ok(Plan::Command {
                command: IntentCommand::Quit,
            }),
        })
        .unwrap();
        assert!(matches!(app.modal, Some(Modal::Confirm(Confirm::Quit(_)))));
        assert!(!app.should_quit);
    }

    #[test]
    fn filtering_navigates_and_opens_the_highlighted_match() {
        let directory = tempfile::tempdir().unwrap();
        // A query can also name a local folder; the highlighted match must still win.
        std::fs::create_dir(directory.path().join("LiMA")).unwrap();
        let mut picker = picker(directory.path());
        let paths: Vec<_> = ["jury-validation", "lima-client", "lima-guard", "prompts"]
            .into_iter()
            .map(|name| directory.path().join("repos").join(name))
            .collect();
        picker.set_projects(paths.clone());
        let _ = picker
            .key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE))
            .unwrap();
        for character in "LiMA".chars() {
            let _ = picker
                .key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE))
                .unwrap();
        }
        assert_eq!(
            picker.visible_projects(0).collect::<Vec<_>>(),
            vec![&paths[1], &paths[2]]
        );
        assert_eq!(picker.selected, 0);
        let _ = picker
            .key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(picker.input, "LiMA");
        assert!(matches!(
            picker
                .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap(),
            Some(ProjectSelection::Folder(path)) if path == paths[2]
        ));
    }

    #[test]
    fn paste_edits_and_late_discovery_keep_the_filtered_selection_valid() {
        let directory = tempfile::tempdir().unwrap();
        let mut picker = picker(directory.path());
        let paths: Vec<_> = ["café-api", "café-ui", "unrelated"]
            .into_iter()
            .map(|name| directory.path().join(name))
            .collect();
        picker.paste("CAFÉ");
        picker.set_projects(paths.clone());
        assert_eq!(
            picker.visible_projects(0).collect::<Vec<_>>(),
            vec![&paths[0], &paths[1]]
        );
        let _ = picker
            .key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .unwrap();
        picker.paste("-ui");
        assert_eq!(
            picker.visible_projects(0).collect::<Vec<_>>(),
            vec![&paths[1]]
        );
        assert_eq!(picker.selected, 0);
        for _ in 0..3 {
            let _ = picker
                .key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
                .unwrap();
        }
        assert_eq!(
            picker.visible_projects(0).collect::<Vec<_>>(),
            vec![&paths[0], &paths[1]]
        );
        let _ = picker
            .key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
            .unwrap();
        assert_eq!(
            picker.visible_projects(0).collect::<Vec<_>>(),
            paths.iter().collect::<Vec<_>>()
        );
        picker.paste("no-such-project");
        assert_eq!(
            picker.visible_projects(0).collect::<Vec<_>>(),
            Vec::<&PathBuf>::new()
        );
        assert!(
            picker
                .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .is_err()
        );
    }

    #[test]
    fn project_picker_pages_follow_the_visible_rows_at_every_supported_height() {
        for (width, height) in (10..=26).flat_map(|height| [(30, height), (80, height)]) {
            let mut picker = picker(Path::new("/work"));
            picker.terminal_path = Some("/work".into());
            picker.set_projects(
                (0..100)
                    .map(|index| PathBuf::from(format!("/work/repo-{index:02}")))
                    .collect(),
            );
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            let mut screen = |picker: &ProjectPicker| {
                terminal
                    .draw(|frame| {
                        ui::draw_project_chooser(
                            frame,
                            &Default::default(),
                            picker,
                            None,
                            false,
                            false,
                        )
                    })
                    .unwrap();
                screen_rows(&terminal)
            };
            let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
            let rows = screen(&picker);
            let page = rows.iter().filter(|row| row.contains("repo-")).count() + 1;
            assert!(rows.iter().any(|row| row.contains("▎ New terminal")));
            assert!(page >= 3, "height {height}: {rows:?}");
            picker.key(key(KeyCode::PageDown)).unwrap();
            assert_eq!(picker.selected, page);
            let selected = format!("▎ repo-{:02}", page - 1);
            let rows = screen(&picker);
            assert!(
                rows.iter()
                    .find(|row| row.contains("repo-"))
                    .unwrap()
                    .contains(&selected)
            );
            picker.key(key(KeyCode::PageUp)).unwrap();
            assert_eq!(picker.selected, 0);
            assert!(
                screen(&picker)
                    .iter()
                    .any(|row| row.contains("▎ New terminal"))
            );

            picker.paste("repo-");
            picker.key(key(KeyCode::End)).unwrap();
            let rows = screen(&picker);
            assert!(rows.iter().any(|row| row.contains("▎ repo-99")));
            assert!(rows.iter().any(|row| row.contains("100/100")));
            picker.key(key(KeyCode::PageDown)).unwrap();
            picker.key(key(KeyCode::Up)).unwrap();
            let rows = screen(&picker);
            assert!(rows.iter().any(|row| row.contains("▎ repo-98")));
            assert!(rows.iter().any(|row| row.contains("repo-99")));
            assert!(matches!(
                picker.key(key(KeyCode::Enter)).unwrap(),
                Some(ProjectSelection::Folder(path)) if path == Path::new("/work/repo-98")
            ));
        }
    }

    #[test]
    fn explicit_folder_paths_take_precedence_over_partial_matches() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("project");
        std::fs::create_dir(&target).unwrap();
        let mut picker = picker(directory.path());
        picker.set_projects(vec![directory.path().join("project-other")]);
        picker.paste(target.to_str().unwrap());
        assert!(matches!(
            picker
                .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap(),
            Some(ProjectSelection::Folder(path)) if path == target
        ));
    }

    #[test]
    fn find_in_pane_reads_history_without_moving_or_typing_into_the_live_terminal() {
        let (mut app, _queued, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("received");
        let session = recording_session(1, directory.path(), app.tx.clone(), &output);
        let parser = session.parser.clone();
        app.project.workspaces[0].sessions.push(session);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(88, 15)).unwrap();
        draw_frame(&mut app, &mut terminal);
        {
            let mut live = parser.lock();
            live.process(b"\x1b[2J\x1b[Hold needle\r\n");
            for _ in 0..25 {
                live.process(b"spacer\r\n");
            }
            live.process(b"new needle");
            live.screen_mut().set_scrollback(2);
        }
        let cursor = parser.lock().screen().cursor_position();
        let shortcut = KeyEvent::new(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        app.handle(Event::Input(crossterm::event::Event::Key(shortcut)))
            .unwrap();
        app.handle(Event::Input(crossterm::event::Event::Paste(
            "needle".into(),
        )))
        .unwrap();
        draw_frame(&mut app, &mut terminal);
        let screen = screen_rows(&terminal).join("\n");
        assert!(
            screen.contains("new needle") && screen.contains("2/2"),
            "{screen}"
        );
        let body = app.panes[0].body;
        let y = screen_rows(&terminal)
            .iter()
            .position(|line| line.contains("new needle"))
            .unwrap() as u16;
        let cells = terminal.backend().buffer();
        assert_ne!(cells[(body.x, y)].bg, cells[(body.x + 4, y)].bg);
        assert_eq!(cells[(body.x + 4, y)].bg, cells[(body.x + 9, y)].bg);
        app.handle(key_event(KeyCode::Enter)).unwrap();
        draw_frame(&mut app, &mut terminal);
        let screen = screen_rows(&terminal).join("\n");
        assert!(
            screen.contains("old needle") && screen.contains("1/2"),
            "{screen}"
        );
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
            .unwrap();
        draw_frame(&mut app, &mut terminal);
        assert!(screen_rows(&terminal).join("\n").contains("2/2"));
        terminal
            .draw(|f| {
                ui::draw_window(f, &mut app, true);
            })
            .unwrap();
        let visible = &screen_rows(&terminal)[usize::from(app.panes[0].area.y)..];
        assert!(visible[0].contains("Find") && visible[0].contains("2/2"));
        assert!(visible[1..].iter().any(|row| row.contains("new needle")));
        assert_eq!(parser.lock().screen().cursor_position(), cursor);
        assert_eq!(parser.lock().screen().scrollback(), 2);
        parser.lock().process(b" and live");
        app.handle(key_event(KeyCode::Esc)).unwrap();
        draw_frame(&mut app, &mut terminal);
        assert!(app.modal.is_none());
        assert!(!screen_rows(&terminal).join("\n").contains(" Find "));
        parser.lock().screen_mut().set_scrollback(0);
        assert!(
            parser
                .lock()
                .screen()
                .contents()
                .contains("new needle and live")
        );
        assert!(std::fs::read(output).unwrap_or_default().is_empty());
    }

    #[test]
    fn command_palette_filters_and_runs_only_a_matching_action() {
        let (mut app, _queued, _events) = interaction_app();
        let shortcut = KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        app.handle(Event::Input(crossterm::event::Event::Key(shortcut)))
            .unwrap();
        let target = app.clipboard_target().expect("palette owns paste");
        app.handle(Event::Input(crossterm::event::Event::Paste(
            "missing".into(),
        )))
        .unwrap();
        app.handle(key_event(KeyCode::Enter)).unwrap();
        assert!(matches!(&app.modal, Some(Modal::Commands(palette)) if palette.matches.is_empty()));
        app.modal_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
            .unwrap();
        for ch in "CRIT exit".chars() {
            app.handle(key_event(KeyCode::Char(ch))).unwrap();
        }
        assert!(matches!(&app.modal, Some(Modal::Commands(palette)) if
            palette.matches.as_slice() == [("Exit Crit", IntentCommand::Quit)]));
        app.handle(key_event(KeyCode::Enter)).unwrap();
        assert!(matches!(app.modal, Some(Modal::Confirm(Confirm::Quit(_)))));
        app.handle(key_event(KeyCode::Esc)).unwrap();
        app.handle(Event::Input(crossterm::event::Event::Key(shortcut)))
            .unwrap();
        assert_ne!(app.clipboard_target(), Some(target));
        app.handle(Event::Input(crossterm::event::Event::Key(shortcut)))
            .unwrap();
        assert!(app.modal.is_none());
    }

    #[test]
    fn modal_choices_require_fresh_acceptance_and_plain_confirmation_keys() {
        let (mut app, _queued, _events) = interaction_app();
        let quit = COMMANDS.len() - 1;
        app.modal = Some(Modal::Commands(CommandPalette {
            selected: quit,
            ..CommandPalette::new(0)
        }));
        app.modal_key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ))
        .unwrap();
        assert!(
            matches!(app.modal, Some(Modal::Commands(ref palette)) if palette.selected == quit)
        );
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert!(matches!(app.modal, Some(Modal::Confirm(Confirm::Quit(_)))));
        for key in [
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT),
            KeyEvent::new_with_kind(KeyCode::Char('y'), KeyModifiers::NONE, KeyEventKind::Repeat),
        ] {
            app.modal_key(key).unwrap();
            assert!(!app.should_quit);
            assert!(matches!(app.modal, Some(Modal::Confirm(Confirm::Quit(_)))));
        }
        app.modal_key(KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT))
            .unwrap();
        assert!(app.should_quit);
    }

    #[test]
    fn compact_intent_dialog_shows_typed_text_question_status_and_controls() {
        let (mut app, queued, _events) = interaction_app();
        app.open_intent().unwrap();
        queued.recv().unwrap();
        let Some(Modal::Intent(dialog)) = &mut app.modal else {
            unreachable!()
        };
        Arc::make_mut(&mut dialog.conversation).push(serde_json::json!({
            "role": "assistant", "content": "Which workspace?"
        }));
        app.handle(Event::Input(crossterm::event::Event::Paste(
            "chosen folder".into(),
        )))
        .unwrap();
        for height in 10..18 {
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(30, height)).unwrap();
            terminal
                .draw(|frame| {
                    ui::draw(frame, &mut app);
                })
                .unwrap();
            let screen = screen_rows(&terminal).join("\n");
            for text in [
                "Which workspace?",
                "› chosen folder",
                "Finding projects",
                "Enter send",
                "Esc close",
            ] {
                assert!(screen.contains(text), "30x{height}: {screen}");
            }
        }
        app.handle(key_event(KeyCode::Enter)).unwrap();
        app.handle(key_event(KeyCode::Char('x'))).unwrap();
        let Some(Modal::Intent(dialog)) = &app.modal else {
            unreachable!()
        };
        assert!(dialog.submitted);
        assert_eq!(dialog.input, "chosen folder");
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(30, 10)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        assert!(
            screen_rows(&terminal)
                .iter()
                .any(|row| row.contains("Waiting for projects"))
        );
    }

    #[test]
    fn intent_error_overflow_keeps_final_cause() {
        let (mut app, queued, _events) = interaction_app();
        app.open_intent().unwrap();
        queued.recv().unwrap();
        let screen = |app: &mut App, height: u16, error: &str| {
            let Some(Modal::Intent(dialog)) = &mut app.modal else {
                panic!("expected interpreter dialog");
            };
            dialog.loading = false;
            dialog.error = Some(error.into());
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(80, height)).unwrap();
            terminal
                .draw(|frame| {
                    ui::draw(frame, app);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..height)
                .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let shown = |rows: &[String], text: &str| rows.iter().any(|row| row.contains(text));
        let controls = |rows: &[String]| {
            rows.iter()
                .any(|row| row.contains("Enter send") && row.contains("Esc close"))
        };
        let long = format!(
            "OMP intent interpreter failed (1): {}FINAL-CAUSE",
            "stderr ".repeat(130)
        );
        let short = "OMP intent interpreter failed (1): model unavailable";
        for height in [18, 24] {
            let rows = screen(&mut app, height, &long);
            assert!(shown(&rows, "FINAL-CAUSE"), "80x{height}: {rows:#?}");
            assert!(shown(&rows, "↑"), "80x{height}: {rows:#?}");
            assert!(controls(&rows), "80x{height}: {rows:#?}");

            let rows = screen(&mut app, height, short);
            assert!(shown(&rows, short), "80x{height}: {rows:#?}");
            assert!(!shown(&rows, "↑"), "80x{height}: {rows:#?}");
            assert!(controls(&rows), "80x{height}: {rows:#?}");
        }
    }

    #[test]
    fn narrowest_tab_bar_keeps_the_focused_tab_clickable() {
        let (mut app, _queued, _events) = interaction_app();
        app.project.active = 1;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(30, 10)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let hit = app
            .tab_hits
            .iter()
            .find(|hit| hit.project.is_none() && hit.workspace == app.focused_index())
            .expect("the focused workspace has no click target");
        assert!(hit.area.width > 0);
        assert!(
            app.chrome_hits
                .iter()
                .all(|(area, _)| hit.area.right() <= area.x)
        );
    }

    #[test]
    fn crowded_tab_bar_keeps_only_the_visible_click_targets() {
        let (mut app, _queued, _events) = interaction_app();
        let tree = app.project.workspaces[0].tree.clone();
        app.project.workspaces = (0..256)
            .map(|index| {
                let mut tree = tree.clone();
                tree.branch = format!("feature/restore-工作区-{index}");
                Workspace::new(tree)
            })
            .collect();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 12)).unwrap();
        for active in [0, 128, 255, 1] {
            app.project.active = active;
            terminal
                .draw(|frame| {
                    ui::draw(frame, &mut app);
                })
                .unwrap();
            let visible: Vec<_> = app.tab_hits.iter().map(|hit| hit.workspace).collect();
            assert!(visible.contains(&active));
            assert!(visible.windows(2).all(|pair| pair[1] == pair[0] + 1));
            assert!(app.tab_hits.iter().all(|hit| hit.area.width > 0));
            assert!(
                app.tab_hits
                    .windows(2)
                    .all(|pair| pair[0].area.right() == pair[1].area.x)
            );
            assert!(app.tab_hits.capacity() < app.project.workspaces.len());
        }
    }

    /// `interaction_app()` listing four checkouts: its two tabs, an unopened `feature/login`
    /// whose folder exists, and a locked `frozen`.
    fn worktree_pane_app(directory: &Path) -> (App, mpsc::Receiver<Job>, mpsc::Receiver<Event>) {
        let (mut app, queued, events) = interaction_app();
        let mut trees: Vec<Worktree> = app
            .project
            .workspaces
            .iter()
            .map(|workspace| workspace.tree.clone())
            .collect();
        std::fs::create_dir(directory.join("feature")).unwrap();
        for (branch, path, locked) in [
            ("feature/login", directory.join("feature"), false),
            ("frozen", PathBuf::from("/interaction-fixture/frozen"), true),
        ] {
            trees.push(Worktree {
                id: branch.into(),
                path,
                branch: branch.into(),
                head: String::new(),
                is_main: false,
                locked,
                bare: false,
                prunable: false,
            });
        }
        app.project.trees = trees;
        (app, queued, events)
    }

    fn key_event(code: KeyCode) -> Event {
        Event::Input(crossterm::event::Event::Key(KeyEvent::new(
            code,
            KeyModifiers::NONE,
        )))
    }

    /// One frame the way the main loop makes it: sessions sized first, then the screen.
    fn draw_frame(app: &mut App, terminal: &mut Terminal<ratatui::backend::TestBackend>) {
        ui::resize_sessions(app, terminal.size().unwrap()).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, app);
            })
            .unwrap();
    }

    fn screen_row(terminal: &Terminal<ratatui::backend::TestBackend>, row: u16) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .map(|column| buffer[(column, row)].symbol())
            .collect()
    }

    fn screen_rows(terminal: &Terminal<ratatui::backend::TestBackend>) -> Vec<String> {
        (0..terminal.backend().buffer().area.height)
            .map(|row| screen_row(terminal, row))
            .collect()
    }

    /// A left press on the first cell of the worktree pane cell that does `action`.
    fn press_worktree_cell(app: &mut App, action: WorktreeHitAction) -> bool {
        let area = app
            .worktree_hits
            .iter()
            .find(|hit| hit.action == action)
            .unwrap_or_else(|| panic!("the frame has no {action:?} cell"))
            .area;
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            area.x + 1,
            area.y,
        ))
        .unwrap()
    }

    #[test]
    fn resource_divider_clamps_and_reopens_at_the_saved_width() {
        use ratatui::backend::TestBackend;
        let (mut app, _jobs, _events) = interaction_app();
        let mut terminal = Terminal::new(TestBackend::new(140, 32)).unwrap();
        app.set_worktree_pane(true);
        draw_frame(&mut app, &mut terminal);
        let panel = app.worktree_area.unwrap();
        assert_eq!(panel.width, 40);
        for (kind, x) in [
            (MouseEventKind::Down(MouseButton::Left), panel.x),
            (MouseEventKind::Drag(MouseButton::Left), 0),
            (MouseEventKind::Up(MouseButton::Left), 0),
        ] {
            app.handle(mouse_event(kind, x, panel.y + 2)).unwrap();
            draw_frame(&mut app, &mut terminal);
        }
        assert_eq!(app.worktree_area.unwrap().width, 93);
        assert_eq!(app.snapshot().resource_width, Some(93));
        app.set_worktree_pane(false);
        assert_eq!(app.resource_columns(140), 0);
        app.set_worktree_pane(true);
        assert_eq!(app.resource_columns(65), 31);
        assert_eq!(app.resource_columns(50), 0);
        assert_eq!(app.resource_columns(140), 93);
    }

    #[test]
    fn resources_omit_dormant_checkouts_but_keep_home_and_live_instances() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = worktree_pane_app(directory.path());
        let live = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(live);
        let exited = sleeping_session(&app, directory.path(), 2);
        exited.alive.store(false, Ordering::Release);
        app.project.workspaces[1].sessions.push(exited);
        let mut home = Project::terminal(directory.path()).unwrap();
        home.order = 1;
        home.name = "Home".into();
        home.workspaces[0].tree.branch = "Home".into();
        home.workspaces[0]
            .sessions
            .push(sleeping_session(&app, directory.path(), 101));
        let mut dormant = Workspace::new(home.workspaces[0].tree.clone());
        dormant.tree.id = "dormant-home".into();
        dormant.tree.branch = "dormant-home".into();
        home.workspaces.push(dormant);
        app.saved_projects.push(home);
        app.worktree_pane = Some(WorktreePane::default());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 35)).unwrap();
        draw_frame(&mut app, &mut terminal);
        assert!(
            app.worktree_hits
                .iter()
                .any(|hit| hit.action == WorktreeHitAction::Session(1))
        );
        assert!(
            app.worktree_hits
                .iter()
                .any(|hit| hit.action == WorktreeHitAction::Session(101))
        );
        assert!(!app.worktree_hits.iter().any(|hit| {
            matches!(
                hit.action,
                WorktreeHitAction::Open {
                    project: 0,
                    tree: 1..=3
                }
            ) || hit.action == WorktreeHitAction::Session(2)
        }));
        let sidebar = app.worktree_area.unwrap();
        let buffer = terminal.backend().buffer();
        let text: String = (sidebar.y..sidebar.bottom())
            .flat_map(|row| (sidebar.x..sidebar.right()).map(move |column| (column, row)))
            .map(|position| buffer[position].symbol())
            .collect();
        assert!(text.contains("Home"), "{text}");
        for dormant in ["feature/login", "frozen", "dormant-home"] {
            assert!(!text.contains(dormant), "{dormant} leaked into {text}");
        }
    }

    #[test]
    fn worktree_pane_toggles_and_lists_the_project_trees() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = worktree_pane_app(directory.path());
        let session = sleeping_session(&app, directory.path(), 1);
        let parser = session.parser.clone();
        app.project.workspaces[0].sessions.push(session);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();

        draw_frame(&mut app, &mut terminal);
        assert!(app.worktree_area.is_none() && app.worktree_hits.is_empty());
        assert_eq!(parser.lock().screen().size(), (28, 96));

        app.state_dirty = false;
        assert!(app.handle(key_event(KeyCode::F(2))).unwrap());
        assert!(app.worktree_pane.is_some());
        assert!(
            !app.state_dirty,
            "the pane is not part of the saved workspace"
        );
        draw_frame(&mut app, &mut terminal);

        // F2 again closes it and gives the terminal its width back.
        assert!(app.handle(key_event(KeyCode::F(2))).unwrap());
        assert!(app.worktree_pane.is_none());
        assert!(app.worktree_area.is_none() && app.worktree_hits.is_empty());
        draw_frame(&mut app, &mut terminal);
        assert!(app.worktree_hits.is_empty());
        assert_eq!(parser.lock().screen().size(), (28, 96));
        assert_ne!(terminal.backend().buffer()[(67, 5)].symbol(), "│");

        // A resize drops the cells of the frame before it; the × cell closes the pane.
        app.handle(key_event(KeyCode::F(2))).unwrap();
        draw_frame(&mut app, &mut terminal);
        assert!(!app.worktree_hits.is_empty());
        app.handle(Event::Input(crossterm::event::Event::Resize(100, 30)))
            .unwrap();
        assert!(app.worktree_hits.is_empty());
        draw_frame(&mut app, &mut terminal);
        assert!(press_worktree_cell(&mut app, WorktreeHitAction::Close));
        assert!(app.worktree_pane.is_none());
    }

    #[test]
    fn worktree_pane_is_hidden_on_narrow_terminals() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = worktree_pane_app(directory.path());
        let session = sleeping_session(&app, directory.path(), 1);
        let parser = session.parser.clone();
        app.project.workspaces[0].sessions.push(session);
        app.worktree_pane = Some(WorktreePane::default());
        for width in [50, 59] {
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(width, 20)).unwrap();
            draw_frame(&mut app, &mut terminal);
            // The sidebar stays hidden and the shell keeps only its usual side gutters.
            assert!(app.worktree_pane.is_some());
            assert!(app.worktree_area.is_none());
            assert!(app.worktree_hits.is_empty());
            assert_eq!(parser.lock().screen().size(), (19, width - 2));
        }
        // 60 columns is the first width that shows it, leaving 34 for the terminal.
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(60, 20)).unwrap();
        draw_frame(&mut app, &mut terminal);
        assert_eq!(app.worktree_area, Some(Rect::new(34, 1, 26, 19)));
        assert_eq!(parser.lock().screen().size(), (19, 34));
    }

    #[test]
    fn worktree_pane_shares_the_width_with_split_panes() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = worktree_pane_app(directory.path());
        app.project.layout = LayoutMode::Vertical;
        app.project.secondary = Some(1);
        app.worktree_pane = Some(WorktreePane::default());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        draw_frame(&mut app, &mut terminal);
        assert_eq!(app.panes.len(), 2);
        assert_eq!(app.worktree_area, Some(Rect::new(67, 2, 33, 22)));
        assert!(app.panes[1].body.right() < 67);
        // At 85 columns the 57 left beside the sidebar cannot hold two panes.
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(85, 24)).unwrap();
        draw_frame(&mut app, &mut terminal);
        assert_eq!(app.panes.len(), 1);
        app.worktree_pane = None;
        draw_frame(&mut app, &mut terminal);
        assert_eq!(app.panes.len(), 2);
    }

    #[test]
    fn clicking_a_row_opens_or_focuses_its_tab() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = worktree_pane_app(directory.path());
        // Both tabs already have a session, so selecting one starts nothing.
        for (id, workspace) in (1..).zip(0..2) {
            let session = sleeping_session(&app, directory.path(), id);
            app.project.workspaces[workspace].sessions.push(session);
        }
        app.next_session = 3;
        app.worktree_pane = Some(WorktreePane::default());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        draw_frame(&mut app, &mut terminal);

        // A checkout becomes a resource only once it has a live instance.
        let mut feature = Workspace::new(app.project.trees[2].clone());
        feature
            .sessions
            .push(sleeping_session(&app, directory.path(), 3));
        app.project.workspaces.push(feature);
        app.focus_tab(None, 2, Some(0)).unwrap();
        assert!(
            app.worktree_hits.is_empty(),
            "the old frame's cells are gone"
        );

        // An open tab only takes the focus: no second tab or session.
        draw_frame(&mut app, &mut terminal);
        press_worktree_cell(
            &mut app,
            WorktreeHitAction::Open {
                project: 0,
                tree: 0,
            },
        );
        assert_eq!(app.project.workspaces.len(), 3);
        assert_eq!(app.focused().tree.id, "main");
        assert_eq!(app.project.workspaces[0].sessions.len(), 1);

        // The listing can change between frames: a click on a row that is gone does nothing.
        draw_frame(&mut app, &mut terminal);
        let stale = app
            .worktree_hits
            .iter()
            .find(|hit| {
                hit.action
                    == WorktreeHitAction::Open {
                        project: 0,
                        tree: 2,
                    }
            })
            .unwrap()
            .area;
        app.project.trees.truncate(2);
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            stale.x + 1,
            stale.y,
        ))
        .unwrap();
        assert_eq!(app.project.workspaces.len(), 3);
        assert_eq!(app.focused().tree.id, "main");
        assert!(app.modal.is_none());
    }

    #[test]
    fn trash_asks_for_confirmation_then_queues_removal_for_that_tree() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = worktree_pane_app(directory.path());
        // Only live resources expose sidebar controls.
        for workspace in 0..2 {
            let session = sleeping_session(&app, directory.path(), workspace as u64 + 1);
            app.project.workspaces[workspace].sessions.push(session);
        }
        let mut frozen = Workspace::new(app.project.trees[3].clone());
        frozen
            .sessions
            .push(sleeping_session(&app, directory.path(), 3));
        app.project.workspaces.push(frozen);
        app.worktree_pane = Some(WorktreePane::default());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        draw_frame(&mut app, &mut terminal);

        // Removal remains available programmatically for an unopened checkout.
        app.worktree_click(WorktreeHitAction::Remove {
            project: 0,
            tree: 2,
        })
        .unwrap();
        assert!(matches!(
            &app.modal,
            Some(Modal::Confirm(Confirm::RemoveWorktree { tree: Some(tree) })) if tree.id == "feature/login"
        ));
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let rows = screen_rows(&terminal);
        assert!(
            rows.iter()
                .any(|row| row.contains("Delete worktree feature/login?")),
            "{rows:#?}"
        );
        assert!(rows.iter().any(|row| row.contains("Branch remains.")));
        assert!(queued.try_recv().is_err());
        app.handle(key_event(KeyCode::Char('y'))).unwrap();
        let Job::Remove { tree, .. } = queued.recv().unwrap() else {
            panic!("expected a removal");
        };
        assert_eq!(tree.id, "feature/login");
        assert!(matches!(
            &app.modal,
            Some(Modal::Removal { tree, error: None, .. }) if tree == "feature/login"
        ));
        // No tab will close, so the progress dialog does not promise one.
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let rows = screen_rows(&terminal);
        assert!(
            rows.iter()
                .any(|row| row.contains("Checking and removing worktree"))
        );
        assert!(
            !rows.iter().any(|row| row.contains("tab will close")),
            "{rows:#?}"
        );
        assert!(
            app.project
                .workspaces
                .iter()
                .all(|workspace| !workspace.removing)
        );
        // Success dismisses the progress dialog and the row, though no tab was involved.
        app.handle(Event::Removed {
            tree: "feature/login".into(),
            result: Ok(()),
            scratch: None,
        })
        .unwrap();
        assert!(app.modal.is_none());
        assert!(
            app.project
                .trees
                .iter()
                .all(|tree| tree.id != "feature/login")
        );
        assert_eq!(app.project.workspaces.len(), 3);

        // An open tab that is not focused: the row picks the checkout, not the focus.
        draw_frame(&mut app, &mut terminal);
        press_worktree_cell(
            &mut app,
            WorktreeHitAction::Remove {
                project: 0,
                tree: 1,
            },
        );
        app.handle(key_event(KeyCode::Char('y'))).unwrap();
        let Job::Remove { tree, .. } = queued.recv().unwrap() else {
            panic!("expected a removal");
        };
        assert_eq!(tree.id, "other");
        assert!(app.project.workspaces[1].removing);
        terminal
            .draw(|frame| {
                ui::draw(frame, &mut app);
            })
            .unwrap();
        let rows = screen_rows(&terminal);
        assert!(
            rows.iter()
                .any(|row| row.contains("The tab will close on success.")),
            "{rows:#?}"
        );
        assert_eq!(app.focused().tree.id, "main");
        app.handle(Event::Removed {
            tree: "other".into(),
            result: Ok(()),
            scratch: None,
        })
        .unwrap();
        assert!(app.modal.is_none(), "the dialog was this removal's");
        assert_eq!(app.project.workspaces.len(), 2);
        assert_eq!(app.focused().tree.id, "main");

        // The main and locked rows only explain why they stay.
        draw_frame(&mut app, &mut terminal);
        press_worktree_cell(
            &mut app,
            WorktreeHitAction::Remove {
                project: 0,
                tree: 0,
            },
        );
        assert!(app.modal.is_none());
        assert!(app.alert.is_some());
        app.handle(key_event(KeyCode::Enter)).unwrap();

        draw_frame(&mut app, &mut terminal);
        press_worktree_cell(
            &mut app,
            WorktreeHitAction::Remove {
                project: 0,
                tree: 1,
            },
        );
        assert!(app.modal.is_none());
        assert!(app.alert.is_some());

        assert!(queued.try_recv().is_err());
    }

    #[test]
    fn removal_commands_still_target_the_focused_checkout() {
        let (mut app, queued, _events) = interaction_app();
        app.project.active = 1;
        app.run_command(IntentCommand::RemoveWorktree).unwrap();
        assert!(matches!(
            &app.modal,
            Some(Modal::Confirm(Confirm::RemoveWorktree { tree: None }))
        ));
        app.modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .unwrap();
        assert!(matches!(queued.recv().unwrap(), Job::Remove { tree, .. } if tree.id == "other"));
        assert!(app.project.workspaces[1].removing);
    }

    #[test]
    fn worktree_pane_scrolls_long_lists_with_the_wheel() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = worktree_pane_app(directory.path());
        for number in 0..12 {
            let mut tree = app.project.trees[2].clone();
            tree.id = format!("extra-{number}");
            tree.branch = format!("extra-{number}");
            app.project.trees.push(tree);
        }
        for (index, tree) in app.project.trees.clone().into_iter().enumerate() {
            let mut workspace = Workspace::new(tree);
            workspace
                .sessions
                .push(sleeping_session(&app, directory.path(), index as u64 + 1));
            app.project.workspaces.push(workspace);
        }
        app.worktree_pane = Some(WorktreePane::default());
        // The check summary shares the sidebar, so measure visible worktree targets.
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 12)).unwrap();
        draw_frame(&mut app, &mut terminal);
        let visible = |app: &App| {
            app.worktree_hits
                .iter()
                .filter_map(|hit| match hit.action {
                    WorktreeHitAction::Open { tree, .. } => Some(tree),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let initial = visible(&app);
        assert_eq!(initial.first(), Some(&0));
        assert!(initial.last().copied().unwrap() < app.project.trees.len() - 1);

        // A click turns a whole page without sending input or changing terminal focus.
        let next = app
            .worktree_hits
            .iter()
            .find_map(|hit| match hit.action {
                WorktreeHitAction::ScrollTo(row) => Some(row),
                _ => None,
            })
            .unwrap();
        assert!(next > 1);
        let active = app.project.active;
        assert!(press_worktree_cell(
            &mut app,
            WorktreeHitAction::ScrollTo(next)
        ));
        draw_frame(&mut app, &mut terminal);
        assert_eq!(app.worktree_pane.as_ref().unwrap().scroll, next);
        assert_eq!(app.project.active, active);
        assert!(visible(&app).first() > initial.last());
        assert!(press_worktree_cell(
            &mut app,
            WorktreeHitAction::ScrollTo(0)
        ));
        draw_frame(&mut app, &mut terminal);
        assert_eq!(visible(&app), initial);

        let wheel = |app: &mut App, kind| app.handle(mouse_event(kind, 80, 5)).unwrap();
        assert!(!wheel(&mut app, MouseEventKind::ScrollUp));
        for _ in 0..3 {
            assert!(wheel(&mut app, MouseEventKind::ScrollDown));
        }
        draw_frame(&mut app, &mut terminal);
        let scrolled = visible(&app);
        assert!(scrolled.first() > initial.first());
        assert!(scrolled.last() > initial.last());

        // Scrolling past the end stops at the last row, and one notch back moves at once.
        for _ in 0..app.project.trees.len() * 2 {
            wheel(&mut app, MouseEventKind::ScrollDown);
        }
        draw_frame(&mut app, &mut terminal);
        let end = visible(&app);
        assert_eq!(end.last(), Some(&(app.project.trees.len() - 1)));
        assert!(end.first() > scrolled.first());
        assert!(!wheel(&mut app, MouseEventKind::ScrollDown));
        assert!(wheel(&mut app, MouseEventKind::ScrollUp));
        draw_frame(&mut app, &mut terminal);
        assert!(visible(&app).first() < end.first());

        // When most rows disappear at the end of the list the remaining page fills immediately.
        app.project.workspaces.truncate(3);
        app.workspace_changed();
        draw_frame(&mut app, &mut terminal);
        assert_eq!(app.worktree_pane.as_ref().unwrap().scroll, 0);
        assert_eq!(visible(&app), [0]);
    }

    #[test]
    fn sidebar_focus_reuses_background_shell_and_shared_split_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = worktree_pane_app(directory.path());
        let mut background = Project::terminal(directory.path()).unwrap();
        background.order = 17;
        background.layout = LayoutMode::Vertical;
        background.secondary = Some(0);
        background.secondary_session = Some(1);
        let first = sleeping_session(&app, directory.path(), 101);
        let second = sleeping_session(&app, directory.path(), 102);
        let pid = second.pid();
        let parser = second.parser.clone();
        parser.lock().process(b"kept shell state");
        background.workspaces[0].sessions.extend([first, second]);
        app.saved_projects.push(background);
        let next_session = app.next_session;

        app.worktree_click(WorktreeHitAction::Session(102)).unwrap();
        assert_eq!(app.project.order, 17);
        assert!(app.project.focus_secondary);
        assert_eq!(app.project.secondary_session, Some(1));
        assert_eq!(app.focused_session().unwrap().id, 102);
        assert_eq!(app.focused_session().unwrap().pid(), pid);
        assert!(Arc::ptr_eq(&app.focused_session().unwrap().parser, &parser));
        assert!(
            parser
                .lock()
                .screen()
                .contents()
                .contains("kept shell state")
        );
        app.worktree_click(WorktreeHitAction::Session(101)).unwrap();
        assert!(!app.project.focus_secondary);
        assert_eq!(app.focused_session().unwrap().id, 101);
        assert_eq!(app.next_session, next_session);
        assert!(queued.try_recv().is_err());

        // Exited and closed identities cannot select a different project or terminal.
        app.project.workspaces[0].sessions[1]
            .alive
            .store(false, Ordering::Release);
        app.worktree_click(WorktreeHitAction::Session(102)).unwrap();
        app.worktree_click(WorktreeHitAction::Session(u64::MAX))
            .unwrap();
        assert_eq!(app.focused_session().unwrap().id, 101);
        app.worktree_click(WorktreeHitAction::Project(0)).unwrap();
        assert_eq!(app.project.order, 0);
        assert!(app.focused().sessions.is_empty());
        assert_eq!(
            app.next_session, next_session,
            "project headers never start OMP"
        );
    }

    #[test]
    fn sidebar_checkout_actions_use_project_identity_not_duplicate_branch_names() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = worktree_pane_app(directory.path());
        let other_directory = tempfile::tempdir().unwrap();
        let (mut other, _other_jobs, _other_events) = worktree_pane_app(other_directory.path());
        other.project.order = 23;
        let common_dir = other_directory.path().join(".git");
        other.project.repository = Some(worktree::Repository {
            root: other_directory.path().to_path_buf(),
            common_dir: common_dir.clone(),
        });
        let expected = other.project.trees[2].clone();
        let session = sleeping_session(&app, other_directory.path(), 201);
        let pid = session.pid();
        other.project.workspaces[1].sessions.push(session);
        app.saved_projects.push(other.project);
        let next_session = app.next_session;

        app.worktree_click(WorktreeHitAction::Open {
            project: 23,
            tree: 2,
        })
        .unwrap();
        assert_eq!(
            app.project.order, 0,
            "program choice leaves current focus intact"
        );
        assert!(matches!(
            &app.modal,
            Some(Modal::ChooseAgent { target: AgentTarget::Checkout { project, tree }, .. })
                if project == &common_dir && tree.path == expected.path
        ));
        app.modal = None;
        app.worktree_click(WorktreeHitAction::Open {
            project: 23,
            tree: 1,
        })
        .unwrap();
        assert_eq!(app.project.order, 23);
        assert_eq!(app.focused_session().unwrap().pid(), pid);
        assert_eq!(app.next_session, next_session);
        app.worktree_click(WorktreeHitAction::Project(0)).unwrap();
        app.worktree_click(WorktreeHitAction::Remove {
            project: 23,
            tree: 2,
        })
        .unwrap();
        assert_eq!(app.project.order, 23);
        assert_eq!(app.project.workspaces[1].sessions[0].pid(), pid);
        app.modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .unwrap();
        let Job::Remove { repository, tree } = queued.try_recv().unwrap() else {
            panic!("expected removal of the explicitly named checkout");
        };
        assert_eq!(repository.common_dir, common_dir);
        assert_eq!(tree.path, expected.path);
        app.modal = None;
        app.saved_projects.clear();
        app.worktree_click(WorktreeHitAction::Remove {
            project: 0,
            tree: 2,
        })
        .unwrap();
        app.worktree_click(WorktreeHitAction::Open {
            project: 0,
            tree: 1,
        })
        .unwrap();
        app.worktree_click(WorktreeHitAction::Project(0)).unwrap();
        assert_eq!(app.project.order, 23);
        assert!(app.modal.is_none());
        assert!(queued.try_recv().is_err());
    }

    #[test]
    fn background_metadata_invalidates_clicks_before_reordered_rows_can_be_used() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = worktree_pane_app(directory.path());
        let mut background = Project::terminal(directory.path()).unwrap();
        background.order = 42;
        let common_dir = directory.path().join(".git");
        background.repository = Some(worktree::Repository {
            root: directory.path().to_path_buf(),
            common_dir: common_dir.clone(),
        });
        background.trees = app.project.trees.clone();
        let mut reordered = background.trees.clone();
        reordered.swap(1, 2);
        for number in 0..12 {
            let mut tree = reordered[2].clone();
            tree.id = format!("background-{number}");
            tree.branch = tree.id.clone();
            reordered.push(tree);
        }
        background.workspaces.clear();
        for (index, tree) in reordered.iter().enumerate() {
            let mut workspace = Workspace::new(tree.clone());
            workspace
                .sessions
                .push(sleeping_session(&app, directory.path(), index as u64 + 1));
            background.workspaces.push(workspace);
        }
        app.saved_projects.push(background);
        app.worktree_pane = Some(WorktreePane::default());
        app.worktree_area = Some(Rect::new(67, 1, 33, 20));
        app.worktree_hits.push(WorktreeHit {
            area: Rect::new(80, 5, 2, 1),
            action: WorktreeHitAction::Remove {
                project: 42,
                tree: 1,
            },
        });
        assert!(
            app.handle(Event::Metadata(vec![(common_dir, reordered)]))
                .unwrap()
        );
        assert!(app.worktree_hits.is_empty());
        app.handle(mouse_event(MouseEventKind::Down(MouseButton::Left), 80, 5))
            .unwrap();
        assert_eq!(app.project.order, 0);
        assert!(app.modal.is_none());
        assert!(queued.try_recv().is_err());

        // Wheel movement is global, not bounded by the focused project's four trees.
        for _ in 0..40 {
            app.handle(mouse_event(MouseEventKind::ScrollDown, 80, 5))
                .unwrap();
        }
        assert_eq!(app.worktree_pane.as_ref().unwrap().scroll, 40);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 12)).unwrap();
        draw_frame(&mut app, &mut terminal);
        assert!(app.worktree_pane.as_ref().unwrap().scroll > app.project.trees.len());
        assert!(
            app.worktree_hits.iter().any(|hit| {
                hit.action
                    == WorktreeHitAction::Open {
                        project: 42,
                        tree: 15,
                    }
            }),
            "the last background checkout is reachable beyond the current tree list"
        );
    }

    #[test]
    fn worktree_pane_mouse_events_never_reach_the_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = worktree_pane_app(directory.path());
        let output = directory.path().join("received");
        let session = recording_session(1, directory.path(), app.tx.clone(), &output);
        app.project.workspaces[0].sessions.push(session);
        app.worktree_pane = Some(WorktreePane::default());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        draw_frame(&mut app, &mut terminal);
        let pane = app.worktree_area.unwrap();
        let body = app.panes[0].body;
        assert!(body.right() <= pane.x);
        // The sidebar and the divider above both panes are outside the child terminal.
        for (column, row) in [
            (body.x + 2, body.y - 1),
            (pane.x + 2, pane.y - 1),
            (pane.x, pane.y + 4),
            (pane.x + 3, pane.y + 3),
            (pane.x + 5, pane.bottom() - 2),
        ] {
            for kind in [
                MouseEventKind::Down(MouseButton::Right),
                MouseEventKind::Down(MouseButton::Middle),
                MouseEventKind::ScrollUp,
                MouseEventKind::ScrollDown,
                MouseEventKind::Moved,
                MouseEventKind::Drag(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                app.handle(mouse_event(kind, column, row)).unwrap();
            }
        }
        assert!(app.mouse_capture.is_none());
        assert!(
            !app.handle(mouse_event(MouseEventKind::Moved, pane.x + 3, pane.y + 3))
                .unwrap()
        );
        // Anything the program had received would come before this click, the one thing
        // that reaches it.
        app.handle(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            body.x + 2,
            body.y + 2,
        ))
        .unwrap();
        wait_for_file(&output, b"\x1b[<0;3;3M");
    }

    #[test]
    fn worktree_pane_keeps_plain_folder_sessions_accessible() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = interaction_app();
        app.project = Project::terminal(directory.path()).unwrap();
        let session = sleeping_session(&app, directory.path(), 1);
        app.project.workspaces[0].sessions.push(session);
        let mut second = Workspace::new(app.project.workspaces[0].tree.clone());
        second.tree.id.push_str("-second");
        second.tree.path.push("second");
        second
            .sessions
            .push(sleeping_session(&app, directory.path(), 2));
        second
            .sessions
            .push(sleeping_session(&app, directory.path(), 3));
        second.selected = 1;
        app.project.workspaces.push(second);
        app.worktree_pane = Some(WorktreePane::default());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        draw_frame(&mut app, &mut terminal);
        assert!(
            app.worktree_hits
                .iter()
                .any(|hit| hit.action == WorktreeHitAction::Session(1))
        );
        assert!(press_worktree_cell(&mut app, WorktreeHitAction::Session(1)));
        assert_eq!(app.focused_session().unwrap().id, 1);
        draw_frame(&mut app, &mut terminal);
        // Both the second folder's heading and its selected session focus that session.
        let targets = app
            .worktree_hits
            .iter()
            .filter(|hit| hit.action == WorktreeHitAction::Session(3))
            .count();
        assert_eq!(targets, 2);
        assert!(press_worktree_cell(&mut app, WorktreeHitAction::Session(3)));
        assert_eq!(app.focused_session().unwrap().id, 3);
    }

    #[test]
    fn worktree_list_follows_the_git_poll_and_new_checkouts() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _queued, _events) = worktree_pane_app(directory.path());
        let common_dir = PathBuf::from("/interaction-fixture/.git");
        let poll = |app: &mut App, trees: Vec<Worktree>| {
            app.handle(Event::Metadata(vec![(common_dir.clone(), trees)]))
                .unwrap()
        };
        // The same listing changes nothing, so it asks for no frame.
        let listed = app.project.trees.clone();
        assert!(!poll(&mut app, listed.clone()));
        // A worktree gone or added elsewhere is kept at the next poll, with no frame to draw
        // while the pane is closed...
        let mut next = listed;
        next.remove(3);
        let mut fresh = next[2].clone();
        fresh.id = "fresh".into();
        fresh.branch = "fresh".into();
        next.push(fresh);
        assert!(!poll(&mut app, next.clone()));
        assert_eq!(app.project.trees, next);
        // ...and with a frame for the pane that lists it.
        app.worktree_pane = Some(WorktreePane::default());
        let mut later = next.clone();
        later.pop();
        assert!(poll(&mut app, later.clone()));
        assert_eq!(app.project.trees, later);
        assert!(!poll(&mut app, later));

        // A checkout made here is listed at once, and once, ahead of the next poll.
        let created = Worktree {
            id: "created".into(),
            path: directory.path().join("feature"),
            branch: "created".into(),
            head: String::new(),
            is_main: false,
            locked: false,
            bare: false,
            prunable: false,
        };
        for _ in 0..2 {
            app.handle(Event::Created {
                project: common_dir.clone(),
                source: PathBuf::from("/interaction-fixture"),
                preparation_error: None,
                agent: None,
                split: None,
                result: Ok(created.clone()),
            })
            .unwrap();
            let listed = app.project.trees.iter().filter(|tree| tree.id == "created");
            assert_eq!(listed.count(), 1);
        }
    }

    #[test]
    fn f2_belongs_to_the_terminal_in_native_mode_and_to_the_launcher_in_ask_crit() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, queued, _events) = interaction_app();
        let output = directory.path().join("received");
        let session = recording_session(1, directory.path(), app.tx.clone(), &output);
        app.project.workspaces[0].sessions.push(session);
        // Native mode forwards every key but F12, F2 included.
        app.native_keys = true;
        app.handle(key_event(KeyCode::F(2))).unwrap();
        assert!(app.worktree_pane.is_none());
        wait_for_file(&output, b"\x1bOQ");
        app.native_keys = false;

        // Ask Crit keeps F2 for its manual controls, whose entry toggles the pane.
        app.open_intent().unwrap();
        queued.recv().unwrap();
        app.handle(key_event(KeyCode::F(2))).unwrap();
        assert!(matches!(app.modal, Some(Modal::Commands(_))));
        assert!(app.worktree_pane.is_none());
        let selected = COMMANDS
            .iter()
            .position(|(_, command)| *command == IntentCommand::Worktrees)
            .unwrap();
        app.modal = Some(Modal::Commands(CommandPalette {
            selected,
            ..CommandPalette::new(0)
        }));
        app.handle(key_event(KeyCode::Enter)).unwrap();
        assert!(app.modal.is_none());
        assert!(app.worktree_pane.is_some());
        app.run_command(IntentCommand::Worktrees).unwrap();
        assert!(app.worktree_pane.is_none());

        // Only a plain F2 is the pane's.
        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::CONTROL] {
            app.handle(Event::Input(crossterm::event::Event::Key(KeyEvent::new(
                KeyCode::F(2),
                modifiers,
            ))))
            .unwrap();
            assert!(app.worktree_pane.is_none());
        }
    }

    #[test]
    fn f3_changes_new_agent_priority_and_saves_the_preference() {
        let (mut app, jobs, _events) = interaction_app();
        let was_background = app.background_agents;
        app.handle(key_event(KeyCode::F(3))).unwrap();
        assert_eq!(app.snapshot().background_agents, !was_background);
        assert!(jobs.try_recv().is_err());
        app.handle(key_event(KeyCode::F(3))).unwrap();
        assert_eq!(app.snapshot().background_agents, was_background);
    }
}
