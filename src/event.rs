use crate::{
    app::{CheckOperation, IntentTarget, LayoutMode, Project},
    checks::View,
    integration::AgentUpdate,
    intent::{Agent, Plan},
    sandbox::CleanReport,
    worktree::Worktree,
};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardTarget {
    Session(u64),
    Dialog(u64),
}

pub enum Event {
    Input(crossterm::event::Event),
    Dirty(u64),
    ProgramStatus(u64),
    DesktopPalette(crate::desktop_frame::PaletteInput),
    WindowColors(Option<crate::kitty::WindowColors>),
    /// The active conversation changed in this pane.
    ChatIdentity {
        session: u64,
        identity: Option<String>,
    },
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            dead_code,
            reason = "Claude live checkpoints require the Linux process reporter"
        )
    )]
    ClaudeChatChanged(u64),
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            dead_code,
            reason = "Gemini live checkpoints require the Linux process reporter"
        )
    )]
    GeminiChatChanged {
        session: u64,
        pid: u32,
        identity: String,
    },
    /// A pane's program ended; `code` says how, for the pane's header.
    Exited {
        session: u64,
        code: String,
        /// Exit code 0, not a signal. False as well when the status could not be read.
        success: bool,
        /// How long the program ran: an agent that ends at once most likely did not start.
        ran: std::time::Duration,
    },
    /// A pane's OSC 52 copy. Only the UI thread may write to the outer terminal.
    Clipboard {
        ty: Vec<u8>,
        data: Vec<u8>,
    },
    /// The system clipboard, read off the UI thread: its text, or why it was unreadable.
    ClipboardText {
        target: ClipboardTarget,
        result: Result<String, String>,
    },
    /// Monotonic receipt time keeps delayed idle cleanup scoped to the completed turn.
    Agent(AgentUpdate, u64),
    ProjectOpened {
        request: u64,
        result: Result<Project, String>,
        agent: Option<Agent>,
        /// Open another tab for the folder instead of selecting the one it already has.
        fresh_tab: bool,
    },
    IntentTargets {
        request: u64,
        result: Result<Vec<IntentTarget>, String>,
    },
    IntentResolved {
        request: u64,
        result: Result<Plan, String>,
    },
    Projects {
        request: u64,
        projects: Vec<PathBuf>,
    },
    Created {
        project: PathBuf,
        source: PathBuf,
        preparation_error: Option<String>,
        agent: Option<Agent>,
        split: Option<LayoutMode>,
        result: Result<Worktree, String>,
    },
    Worktrees {
        request: u64,
        project: PathBuf,
        result: Result<Vec<Worktree>, String>,
        agent: Option<Agent>,
    },
    /// Background Git discovery: each repository that changed since its last listing and listed
    /// successfully, keyed by its common directory. Unchanged repositories and failures leave the
    /// last known metadata intact.
    Metadata(Vec<(PathBuf, Vec<Worktree>)>),
    Removed {
        tree: String,
        result: Result<(), String>,
        /// Why the removed checkout's scratch could not be removed from the sandbox, when it
        /// could not: only a warning, as the checkout itself is gone.
        scratch: Option<String>,
    },
    Services {
        path: PathBuf,
        result: Result<Vec<crate::compose::Service>, String>,
    },
    #[cfg_attr(
        all(not(target_os = "linux"), not(test)),
        expect(
            dead_code,
            reason = "the checks watcher is Linux-only until macOS has one"
        )
    )]
    ChecksChanged(Vec<View>),
    CheckResult {
        tree: String,
        operation: CheckOperation,
        prepared: bool,
        result: Result<Option<View>, String>,
    },
    /// The agent CPU limit could not be applied: an asynchronous error for a dialog.
    #[cfg(target_os = "linux")]
    CpuLimit(String),
    /// A pass over the sandbox ended: what it removed, or why the sandbox could not be read.
    SandboxCleaned(Result<CleanReport, String>),
    LinkedJobsChanged,
    HandoffPrepared {
        job: crate::link::JobId,
        result: Result<Option<crate::link::HandoffClaim>, String>,
    },
    /// An orderly termination gives eligible chats a bounded chance to move.
    DrainOnShutdown,
    /// A checkout sent to a paired device landed there, or why it did not.
    LinkOffloaded {
        token: u64,
        result: Result<crate::link::Landed, String>,
    },
    /// A viewer on another device, to which the pane is mirrored, has a terminal of this size.
    ViewResized {
        session: u64,
        viewer: u64,
        rows: u16,
        cols: u16,
    },
    /// A viewer on another device stopped watching the pane.
    ViewClosed(u64),
    Error(String),
    Shutdown,
}

impl Event {
    pub(crate) fn from_shutdown_signal(signal: i32) -> Self {
        if signal == libc::SIGTERM {
            Self::DrainOnShutdown
        } else {
            Self::Shutdown
        }
    }
}
