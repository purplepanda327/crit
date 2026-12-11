use crate::{
    codex_chat,
    event::Event,
    integration::{self, AgentState, Resume},
    intent::Agent,
    keys, kitty,
    link::{DeviceId, RequestId},
    sandbox::Sandbox,
};
use anyhow::{Context, Result, bail, ensure};
use crossterm::event::{KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use parking_lot::Mutex;
use portable_pty::{CommandBuilder, MasterPty, PtySize};
use ratatui::layout::Position;
#[cfg(target_os = "linux")]
use std::os::{fd::FromRawFd, unix::process::CommandExt};
#[cfg(any(not(target_os = "linux"), test))]
#[path = "terminal/posix.rs"]
pub(crate) mod posix;
mod scheduling;
pub(crate) mod view;
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    net::Shutdown,
    os::fd::{AsRawFd, OwnedFd},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, TrySendError},
    },
    time::{Duration, Instant},
};

/// A new terminal can inherit Crit's environment. Only the original pane shares
/// the POSIX session of its PTY supervisor.
pub(crate) fn inside_crit_pane() -> bool {
    std::env::var("CRIT_PANE_PID")
        .ok()
        .and_then(|pid| pid.parse::<libc::pid_t>().ok())
        .is_some_and(|pid| pid > 0 && pid == unsafe { libc::getsid(0) })
}

fn succeeded(output: Output, operation: &str) -> Result<Output> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "{operation}: {}{}{}",
            stderr.trim_end(),
            if stderr.is_empty() { "" } else { "\n" },
            stdout.trim_end()
        );
    }
    Ok(output)
}

/// Bounded, supervised capture for startup helpers. Descendants are stopped on failure.
pub(crate) fn output_within(
    command: &mut Command,
    operation: &str,
    deadline: Duration,
) -> Result<Output> {
    output_within_input(command, operation, deadline, std::process::Stdio::null())
}

pub(crate) fn output_within_input(
    command: &mut Command,
    operation: &str,
    deadline: Duration,
    input: std::process::Stdio,
) -> Result<Output> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    ensure!(!deadline.is_zero(), "{operation}: command deadline expired");

    // Nonblocking drains keep the deadline valid even when a plugin forks a
    // descendant that inherits stdout. Never wait on unbounded reader threads.
    fn drain(pipe: &mut impl Read, bytes: &mut Vec<u8>) -> Result<bool> {
        let mut buffer = [0; 8192];
        for _ in 0..4 {
            match pipe.read(&mut buffer) {
                Ok(0) => return Ok(true),
                Ok(count) => {
                    ensure!(
                        bytes.len() + count <= 16 * 1024 * 1024,
                        "output exceeded the 16 MiB command limit"
                    );
                    bytes.extend_from_slice(&buffer[..count]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    #[cfg(not(test))]
    {
        // This supervisor must outlive a killed operation/worker/guardian so
        // detached Compose-plugin descendants cannot survive their owner.
        let parent = std::process::id();
        let mut supervised = Command::new(crate::platform::running_executable()?);
        supervised.args(["__pane", "--parent", &parent.to_string(), "--"]);
        supervised
            .arg(command.get_program())
            .args(command.get_args());
        if let Some(directory) = command.get_current_dir() {
            supervised.current_dir(directory);
        }
        for (key, value) in command.get_envs() {
            if let Some(value) = value {
                supervised.env(key, value);
            } else {
                supervised.env_remove(key);
            }
        }
        *command = supervised;
    }
    let mut child = command
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("{operation}: could not launch command"))?;
    let mut stdout = child.stdout.take().context("command stdout missing")?;
    let mut stderr = child.stderr.take().context("command stderr missing")?;
    let result = (|| -> Result<(Vec<u8>, Vec<u8>)> {
        for fd in [stdout.as_raw_fd(), stderr.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            ensure!(
                flags >= 0
                    && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
                "could not make command output nonblocking"
            );
        }
        let mut out = Vec::new();
        let mut err = Vec::new();
        let started = Instant::now();
        loop {
            let previous = (out.len(), err.len());
            let out_done = drain(&mut stdout, &mut out)?;
            let err_done = drain(&mut stderr, &mut err)?;
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let waited = unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id(),
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if waited < 0 {
                return Err(std::io::Error::last_os_error()).context("wait for captured command");
            }
            if unsafe { info.si_pid() } != 0 {
                // Keep the leader unreaped until descendants are signalled:
                // its process-group identity cannot be reused in this gap.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                if out_done && err_done {
                    return Ok((out, err));
                }
            }
            ensure!(
                started.elapsed() < deadline,
                "{operation}: command did not answer within {}s",
                deadline.as_secs_f64()
            );
            if previous == (out.len(), err.len()) {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    })();
    #[cfg(not(test))]
    if result.is_err() {
        // Let __pane terminate and reap its separately grouped descendants
        // before escalating. Killing the supervisor first would orphan them.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let closing = Instant::now();
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let waited = unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id(),
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if waited < 0
                || unsafe { info.si_pid() } != 0
                || closing.elapsed() >= Duration::from_secs(4)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    let status = child
        .wait()
        .with_context(|| format!("{operation}: reap captured command"))?;
    let (stdout, stderr) = result?;
    succeeded(
        Output {
            status,
            stdout,
            stderr,
        },
        operation,
    )
}

/// Chunks queued for one pane's PTY before further input is refused. A keystroke
/// is one chunk and a scripted burst can outrun the writer thread, so this
/// matches the 4 KiB of typed-ahead input a PTY itself buffers.
const INPUT_QUEUE: usize = 4096;
/// Chunks of output that may wait for a viewer on another device, at most 8 KiB each. A viewer
/// that falls further behind is dropped rather than held in memory.
const MIRROR_QUEUE: usize = 1024;

/// How long an app's synchronized update (DEC mode 2026) holds its pane's frame. An app that
/// never ends its update must not freeze the pane; terminals bound the mode the same way.
const SYNC_HOLD: Duration = Duration::from_millis(100);

/// How long after a resize a pane's frame keeps waiting out its app's output bursts, each until
/// the app has been quiet for `RESIZE_QUIET`: an app settles in passes, and OMP re-renders
/// everything about 140 ms after the resize. An app that keeps writing must not freeze the pane.
const RESIZE_SETTLE_MAX: Duration = Duration::from_millis(400);

/// How long it waits for an app that has painted nothing since the resize. One that does not
/// repaint on a resize, like `sleep` or `cat`, is drawn with its grid cut, as Kitty shows it.
const RESIZE_SILENT_MAX: Duration = Duration::from_millis(80);

/// How long an app's output must have been quiet before its resized pane is drawn. An app
/// repaints in a burst: OMP follows a full re-render with a correction 17 ms later.
const RESIZE_QUIET: Duration = Duration::from_millis(30);

/// Everything bound for a pane's PTY. One queue keeps typed input and terminal
/// replies in order, and only the writer thread ever blocks on the PTY.
enum Input {
    Bytes(Vec<u8>),
    /// An OSC 10 or 11 query, resolved off the reader thread.
    DefaultColor(ColorQuery),
}

#[derive(Clone, Copy)]
enum ColorQuery {
    Foreground,
    Background,
    Both,
}

pub type Parser = vt100::Parser<Responses>;

pub(crate) struct RemoteHost {
    pub reconnect_error: Option<String>,
    /// A start acknowledgement can arrive before the host first publishes the job.
    pub listed_once: bool,
    pub label: String,
    pub device: crate::link::DeviceId,
    pub job: crate::link::JobId,
}

pub struct Session {
    pub label: Option<String>,
    /// Execution host of a mirrored pane. Kept separate from its user-editable title.
    pub(crate) remote_host: Option<RemoteHost>,
    pub id: u64,
    handoff_input_paused: bool,
    pub kind: String,
    pub launch_cwd: PathBuf,
    pub state: AgentState,
    /// A completed turn not yet viewed in its tab while the window is focused. Not persisted.
    pub completed: bool,
    pub program_status: Option<crate::program_status::Summary>,
    pub program_unread: bool,
    pub message: Option<String>,
    pub resume: Option<String>,
    /// The directory lives exactly as long as this dedicated pane. Its socket is host-local.
    codex_backend: Option<tempfile::TempDir>,
    pub parser: Arc<Mutex<Parser>>,
    pub dirty: Arc<AtomicBool>,
    pub alive: Arc<AtomicBool>,
    /// Set by the reader thread once text shows on the screen; the pane is blank until then.
    output: Arc<AtomicBool>,
    master: Box<dyn MasterPty + Send>,
    input: SyncSender<Input>,
    /// Pins the supervisor even after its PID has been recycled.
    #[cfg(target_os = "linux")]
    supervisor: OwnedFd,
    #[cfg(not(target_os = "linux"))]
    supervisor: Arc<posix::PaneChild>,
    pid: Option<u32>,
    /// The last fitted view is also the coordinate map for pointer input.
    fitted: std::cell::RefCell<Option<view::FittedView>>,
    fitted_revision: std::cell::Cell<u64>,
    preview: std::cell::RefCell<Option<(u64, view::FittedView)>>,
    view_scroll: std::cell::Cell<Option<usize>>,
    view_column: std::cell::Cell<Option<usize>>,
    /// While reading rewrapped history, keep its rows stable through incoming repaints.
    reading: std::cell::RefCell<Option<Box<view::ReadingScreen>>>,
    /// The size actually applied to the PTY.
    size: (u16, u16),
    /// The app's open synchronized update, shared with the parser's callbacks.
    sync: Arc<AtomicU64>,
    /// When the pane last changed size while it showed something, as `clock` stamps it; 0 while
    /// no resize waits for its app to repaint. Only the UI thread writes it, see `resize_hold`.
    resized: AtomicU64,
    /// When the reader last processed output since that resize, as `clock` stamps it; 0: none.
    quiet_since: Arc<AtomicU64>,
}

impl Session {
    // Everything a launch needs, each used once; a parameter struct would only move the list.
    #[expect(clippy::too_many_arguments)]
    pub fn spawn(
        id: u64,
        kind: &str,
        resume: Option<Resume<'_>>,
        cwd: &Path,
        socket: &Path,
        tx: SyncSender<Event>,
        rows: u16,
        cols: u16,
        command: Option<(String, Vec<String>)>,
        background_agents: bool,
        sandbox: Option<&Sandbox>,
    ) -> Result<Self> {
        // Every pane keeps its scratch in its workspace's directory in the sandbox. One that
        // cannot be made is no reason to refuse the pane: it then uses Crit's own temp folder.
        let scratch = sandbox.and_then(|sandbox| sandbox.workspace(cwd).ok());
        let codex_backend = (kind == "codex" && command.is_none())
            .then(|| codex_chat::viewport::directory().ok())
            .flatten();
        let (program, args, extra_env) = if let Some((program, args)) = command {
            (program, args, Vec::new())
        } else if kind == "shell" {
            crate::native_chat::shell_command(socket, id)
        } else {
            integration::command(kind, id, socket, resume, scratch.as_ref())?
        };
        let window = std::process::id();
        let executable = crate::platform::executable_argument()?;
        let initial_resume = match resume {
            Some(Resume::Chat(identity) | Resume::Interrupted(identity)) => {
                Some(identity.to_owned())
            }
            _ if kind == "gemini" => args
                .windows(2)
                .find(|a| a[0] == "--session-id")
                .map(|a| a[1].clone()),
            _ => None,
        };
        let mut supervised = vec!["__pane".into(), "--parent".into(), window.to_string()];
        #[cfg(target_os = "linux")]
        supervised.extend(["--parent-start".into(), process_start(window)?.to_string()]);
        supervised.extend(["--".into(), program]);
        supervised.extend(args);
        #[cfg(test)]
        let pane_test_args = serde_json::to_string(&supervised[1..])?;
        // Keep libtest's own banner out of the pane; the fixture restores the PTY
        // descriptors before starting the real supervised program.
        #[cfg(test)]
        let (program, supervised) = (
            "/bin/sh".to_owned(),
            vec![
                "-c".into(),
                "exec 3>&1; exec >/dev/null 2>&1; exec \"$@\"".into(),
                "crit-pane-test".into(),
                executable.clone(),
                "--exact".into(),
                "terminal::tests::supervisor_process_fixture".into(),
                "--nocapture".into(),
            ],
        );
        #[cfg(not(test))]
        let program = executable.clone();
        let rows = rows.max(2);
        let cols = cols.max(2);
        // The link helper waits for the first layout before advertising a size.
        // Opening or restoring a background viewer must not resize the hosted app.
        let initial_pty_size = if kind == "remote" {
            (0, 0)
        } else {
            (rows, cols)
        };
        let pair = portable_pty::native_pty_system().openpty(PtySize {
            rows: initial_pty_size.0,
            cols: initial_pty_size.1,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut builder = CommandBuilder::new(&program);
        builder.args(&supervised);
        builder.cwd(cwd);
        for (name, _) in std::env::vars_os() {
            let name_str = name.to_string_lossy();
            if name_str.starts_with("HERDR_")
                || (name_str.starts_with("CRIT_") && name_str != "CRIT_NO_SELF_UPDATE")
                || matches!(
                    name_str.as_ref(),
                    "OMPCODE"
                        | "PI_SESSION_FILE"
                        | "PI_ARTIFACTS_DIR"
                        | "PI_TOOL_BRIDGE_URL"
                        | "PI_TOOL_BRIDGE_SESSION"
                        | "PI_EVAL_LOCAL_ROOTS"
                        | "GHOSTTY_SURFACE_ID"
                        | "KITTY_WINDOW_ID"
                        | "KITTY_LISTEN_ON"
                        | "WINDOWID"
                        | "TMUX"
                        | "TMUX_PANE"
                )
            {
                builder.env_remove(name);
            }
        }
        if background_agents && Agent::from_kind(kind).is_some_and(|agent| agent != Agent::Shell) {
            builder.env("CRIT_PANE_LOW_PRIORITY", "1");
        }
        builder.env("TERM", "xterm-256color");
        // A manually started OpenCode in a shell or another agent's terminal
        // gets the same layout as a launched, resumed or offloaded OpenCode.
        if kind != "remote" {
            let inherited = std::env::var("OPENCODE_CLI_CONFIG_CONTENT").unwrap_or_default();
            builder.env(
                "OPENCODE_CLI_CONFIG_CONTENT",
                integration::opencode_cli_layout(&inherited),
            );
        }
        builder.env("TERM_PROGRAM", "crit");
        builder.env("COLORTERM", "truecolor");
        builder.env("CRIT_WORKTREE", cwd);
        if let Some(scratch) = &scratch {
            for name in ["TMPDIR", "TMP", "TEMP"] {
                builder.env(name, &scratch.dir);
            }
        }
        for (key, value) in extra_env {
            builder.env(key, value);
        }
        if let Some(dir) = &codex_backend {
            builder.env(
                codex_chat::viewport::SOCKET_ENV,
                codex_chat::viewport::socket(dir),
            );
        }
        builder.env("CRIT_WINDOW_PID", window.to_string());
        builder.env("CRIT_SESSION", id.to_string());
        builder.env("CRIT_BIN", executable);
        #[cfg(test)]
        {
            builder.env("CRIT_PANE_TEST_ARGS", pane_test_args);
            builder.env("CRIT_PANE_TEST_TTY", "1");
        }
        // These only need the master; taking them first means a failure here
        // cannot leave a started child behind.
        let writer = pair.master.take_writer()?;
        let mut reader = pair.master.try_clone_reader()?;
        let mut child = pair
            .slave
            .spawn_command(builder)
            .with_context(|| format!("launching {program} in {}", cwd.display()))?;
        drop(pair.slave);
        let pid = child.process_id();
        #[cfg(target_os = "linux")]
        let supervisor = match pid.and_then(|pid| pidfd(pid).ok()) {
            Some(fd) => fd,
            None => {
                kill_and_reap(pid);
                bail!("opening pane supervisor pidfd");
            }
        };
        #[cfg(not(target_os = "linux"))]
        let supervisor = Arc::new(posix::PaneChild::new(
            pid.context("pane supervisor PID unavailable")?,
        ));
        #[cfg(not(target_os = "linux"))]
        let wait_supervisor = supervisor.clone();
        let (input, queue) = std::sync::mpsc::sync_channel(INPUT_QUEUE);
        let mut responses = Responses::new(input.clone());
        responses.track_codex = matches!(kind, "codex" | "codex-view");
        // Terminal queries and clipboard writes belong to the device running the program.
        responses.muted = kind == "remote";
        // Shell titles belong to the foreground job that emitted them.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if kind == "shell"
            && let Some(fd) = pair.master.as_raw_fd()
        {
            // This copy lives as long as the parser/reader, even if the session is dropped first.
            let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
            responses.shell_pty = borrowed.try_clone_to_owned().ok();
        }
        let sync = responses.sync.clone();
        let parser = Arc::new(Mutex::new(Parser::new_with_callbacks(
            rows, cols, 512, responses,
        )));
        let dirty = Arc::new(AtomicBool::new(true));
        let alive = Arc::new(AtomicBool::new(true));
        let output = Arc::new(AtomicBool::new(false));
        let quiet_since = Arc::new(AtomicU64::new(0));
        let reader_parser = parser.clone();
        let reader_cwd = cwd.to_owned();
        let reader_dirty = dirty.clone();
        let reader_output = output.clone();
        let reader_quiet = quiet_since.clone();
        let wait_alive = alive.clone();
        let wait_parser = parser.clone();
        let wait_tx = tx.clone();
        // The child is running; a thread that cannot start must not leave it unreaped.
        let abandon = |error: std::io::Error| {
            kill_and_reap(pid);
            error
        };
        std::thread::Builder::new()
            .name(format!("pty-write-{id}"))
            .spawn(move || write_pty(writer, queue))
            .map_err(abandon)?;
        std::thread::Builder::new()
            .name(format!("pty-{id}"))
            .spawn(move || {
                let mut buffer = [0_u8; 8192];
                let mut painted = false;
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            // Only the UI thread writes to the outer terminal, so
                            // hand it the copy once the parser lock is released.
                            let (copy, title, status, wake) = {
                                let mut parser = reader_parser.lock();
                                parser.process(&buffer[..count]);
                                parser
                                    .callbacks_mut()
                                    .mirror_output(|| buffer[..count].into());
                                // A resized pane is drawn once its app's output has gone quiet.
                                reader_quiet.store(clock(), Ordering::Release);
                                // Terminal setup (alternate screen, mouse modes, queries) and
                                // a screen of blanks show nothing, and an app can send both
                                // seconds before its first frame: the pane has output once a
                                // visible character is on its screen. Checked until then, under
                                // the lock of the bytes, so a frame sees both or neither.
                                if !painted && shows_text(parser.screen()) {
                                    painted = true;
                                    reader_output.store(true, Ordering::Release);
                                }
                                let callbacks = parser.callbacks_mut();
                                let finished = callbacks.wake_on_sync_end
                                    && callbacks.sync.load(Ordering::Acquire) == 0;
                                if finished {
                                    callbacks.wake_on_sync_end = false;
                                }
                                // Resize and draw re-arm the notification under this same lock.
                                let wake = !reader_dirty.swap(true, Ordering::AcqRel) || finished;
                                let title = std::mem::take(&mut callbacks.codex_changed)
                                    .then(|| callbacks.codex_title.clone())
                                    .flatten();
                                (
                                    callbacks.clipboard.take(),
                                    title,
                                    callbacks.status.notify(),
                                    wake,
                                )
                            };
                            if status {
                                let _ = tx.send(Event::ProgramStatus(id));
                            }
                            if let Some((hint, group)) = title {
                                // Resolving a truncated thread ID can touch the native index.
                                // Keep that work, and potentially blocking sends, outside the parser lock.
                                let identity = hint.resolve(&reader_cwd, group);
                                if let Some(id) = &identity
                                    && matches!(hint, codex_chat::Title::Prefix(_))
                                {
                                    // Each PTY has exactly one reader. Until this thread reads the
                                    // next chunk the latest title cannot move to a different chat.
                                    reader_parser.lock().callbacks_mut().codex_title =
                                        Some((codex_chat::Title::Exact(id.clone()), group));
                                }
                                let _ = tx.send(Event::ChatIdentity {
                                    session: id,
                                    identity,
                                });
                            }
                            if let Some((ty, data)) = copy {
                                let _ = tx.send(Event::Clipboard { ty, data });
                            }
                            // Wait out a full queue after releasing the lock. Losing this
                            // notification could leave the pane stale until its next output.
                            if wake {
                                let _ = tx.send(Event::Dirty(id));
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => {
                            if error.raw_os_error() != Some(libc::EIO) {
                                let _ = tx.send(Event::Error(format!("PTY {id}: {error}")));
                            }
                            break;
                        }
                    }
                }
                reader_parser.lock().callbacks_mut().mirrors.clear();
            })
            .map_err(abandon)?;
        // A background job can hold the PTY open after the child has exited, so
        // the child is reaped here rather than when the reader sees EOF.
        std::thread::Builder::new()
            .name(format!("pty-wait-{id}"))
            .spawn(move || {
                // This thread starts right after the child, so this is when the child started.
                let started = Instant::now();
                #[cfg(target_os = "linux")]
                let waited = child.wait();
                #[cfg(not(target_os = "linux"))]
                let waited = wait_supervisor.wait(|| child.wait());
                let (code, success) = match waited {
                    Ok(status) => (status.to_string(), status.success()),
                    Err(error) => (error.to_string(), false),
                };
                wait_alive.store(false, Ordering::Release);
                wait_parser.lock().callbacks_mut().mirrors.clear();
                let _ = wait_tx.send(Event::Exited {
                    session: id,
                    code,
                    success,
                    ran: started.elapsed(),
                });
            })
            .map_err(abandon)?;
        Ok(Self {
            label: None,
            remote_host: None,
            handoff_input_paused: false,
            id,
            kind: kind.into(),
            launch_cwd: cwd.to_owned(),
            state: if kind == "shell" {
                AgentState::Idle
            } else {
                AgentState::Unknown
            },
            completed: false,
            program_status: None,
            program_unread: false,
            message: None,
            resume: initial_resume,
            codex_backend,
            parser,
            dirty,
            alive,
            output,
            master: pair.master,
            input,
            supervisor,
            pid,
            fitted: std::cell::RefCell::new(None),
            fitted_revision: std::cell::Cell::new(0),
            preview: std::cell::RefCell::new(None),
            view_scroll: std::cell::Cell::new(None),
            view_column: std::cell::Cell::new(None),
            reading: std::cell::RefCell::new(None),
            size: initial_pty_size,
            sync,
            resized: AtomicU64::new(0),
            quiet_since,
        })
    }

    pub fn refresh_program_status(&mut self, exited: bool) {
        let mut parser = self.parser.lock();
        let records = &mut parser.callbacks_mut().status;
        if exited || !self.alive.load(Ordering::Acquire) {
            records.prompt();
        }
        let current = records.current();
        if current != self.program_status {
            self.program_unread = current
                .as_ref()
                .is_some_and(|report| report.state.finished());
            self.program_status = current;
        }
    }

    pub(crate) fn view_on_peer(
        &mut self,
        device: &DeviceId,
        size: (u16, u16),
        native_size: Option<(u16, u16)>,
        socket: UnixStream,
        tx: SyncSender<Event>,
    ) -> Result<()> {
        ensure!(self.alive.load(Ordering::Acquire), "that job has ended");
        ensure!(!self.handoff_input_paused, "that job is moving");
        ensure!(
            native_size.is_none_or(|(r, c)| crate::link::stream::valid_size(r, c)),
            "invalid native viewport size"
        );
        let native = if let Some((rows, cols)) = native_size
            && let Some(backend) = self
                .codex_backend
                .as_ref()
                .map(codex_chat::viewport::socket)
            && codex_chat::viewport::listening(&backend)
            && let Some(id) = self
                .codex_identity()
                .filter(|id| crate::native_chat::is_uuid(id))
            && codex_chat::viewport::can_resume(&self.launch_cwd, &id)
        {
            let mut args = codex_chat::viewport::client_options(&backend);
            args.extend(["resume".into(), id.clone()]);
            // This transient frontend has no app tab, inventory entry, or workspace restore state.
            let (events, _) = std::sync::mpsc::sync_channel(0);
            Some(Session::spawn(
                self.id,
                "codex-view",
                Some(Resume::Chat(&id)),
                &self.launch_cwd,
                Path::new(""),
                events,
                rows,
                cols,
                Some(("codex".into(), args)),
                false,
                None,
            )?)
        } else {
            None
        };
        self.mirror(device, size, socket, tx, native)
    }

    /// A native client owns its PTY and resize stream. A cell mirror uses the owner's PTY.
    fn mirror(
        &mut self,
        device: &DeviceId,
        size: (u16, u16),
        socket: UnixStream,
        tx: SyncSender<Event>,
        mut native: Option<Session>,
    ) -> Result<()> {
        use crate::link::stream::{
            DATA, NATIVE_VIEW, RESIZE, frame_size, read_frame, valid_size, write_frame,
        };
        ensure!(valid_size(size.0, size.1), "invalid viewer size");
        ensure!(self.alive.load(Ordering::Acquire), "that job has ended");
        ensure!(!self.handoff_input_paused, "that job is moving");
        let close_token = RequestId::random()?;
        let id = self.id;
        let (output, printed) = std::sync::mpsc::sync_channel::<Arc<[u8]>>(MIRROR_QUEUE);
        let connection = Arc::new(MirrorConnection {
            socket,
            closed: AtomicBool::new(false),
            closing_job: AtomicBool::new(false),
            thread: native.as_ref().and_then(|session| session.resume.clone()),
        });
        let write_connection = connection.clone();
        let write_tx = tx.clone();
        std::thread::Builder::new()
            .name(format!("pty-mirror-{id}"))
            .spawn(move || {
                for bytes in printed {
                    if write_frame(&write_connection.socket, DATA, &bytes).is_err() {
                        break;
                    }
                }
                write_connection.end(id, &write_tx);
            })?;
        let independent = native.is_some();
        let surface = native.as_ref().unwrap_or(self);
        let input = surface.input.clone();
        let surface_parser = surface.parser.clone();
        let surface_alive = surface.alive.clone();
        let surface_size = surface.size;
        let read_connection = connection.clone();
        std::thread::Builder::new()
            .name(format!("pty-viewer-{id}"))
            .spawn(move || {
                let mut payload = Vec::new();
                while let Ok(Some(kind)) = read_frame(&read_connection.socket, &mut payload) {
                    let sent = match kind {
                        DATA if !payload.is_empty() => input
                            .try_send(Input::Bytes(std::mem::take(&mut payload)))
                            .is_ok(),
                        RESIZE => match (native.as_mut(), frame_size(&payload)) {
                            (Some(surface), Some((rows, cols))) => {
                                surface.resize(rows, cols).is_ok()
                            }
                            _ => true,
                        },
                        DATA => true,
                        _ => unreachable!("read_frame validated the frame kind"),
                    };
                    if !sent {
                        break;
                    }
                }
                read_connection.end(id, &tx);
            })?;
        let mut parser = surface_parser.lock();
        ensure!(
            self.alive.load(Ordering::Acquire) && surface_alive.load(Ordering::Acquire),
            "that job has ended"
        );
        ensure!(
            !connection.closed.load(Ordering::Acquire),
            "viewer disconnected"
        );
        ensure!(
            connection.still_viewing(parser.callbacks()),
            "the chat changed during attachment"
        );
        let mut owner = independent.then(|| self.parser.lock());
        if let Some(owner) = &owner {
            ensure!(
                self.alive.load(Ordering::Acquire) && connection.still_viewing(owner.callbacks()),
                "the hosted chat changed during attachment"
            );
        }
        let mut shown = Vec::new();
        if independent {
            shown.extend_from_slice(NATIVE_VIEW);
        }
        shown.extend(grid_marker(surface_size));
        // Only this authenticated attachment receives its token, before any agent output.
        // An older viewer ignores the private OSC.
        write!(shown, "\x1b]7502;view;{close_token}\x07")?;
        if self.kind == "codex" {
            shown.extend_from_slice(b"\x1b]7502;layout;codex\x07");
        }
        // The initial snapshot can span frames. Only present the visible
        // buffer after both buffers and their input modes are in place.
        shown.extend_from_slice(b"\x1b[?2026h");
        let [primary, alternate] = &parser.callbacks().keyboard;
        primary.write_state(&mut shown)?;
        if alternate.depth != 0 || alternate.flags != 0 {
            shown.extend_from_slice(b"\x1b[?47h");
            alternate.write_state(&mut shown)?;
            shown.extend_from_slice(b"\x1b[?47l");
        }
        parser.screen().write_live_state(&mut shown);
        if parser.callbacks().sync.load(Ordering::Acquire) == 0 {
            shown.extend_from_slice(b"\x1b[?2026l");
        }
        // Under the lock of the reader, so that the viewer misses no byte and gets none twice.
        let _ = output.try_send(shown.into());
        if let Some(owner) = &mut owner {
            owner.callbacks_mut().mirrors.push(Mirror {
                device: device.clone(),
                close_token: close_token.clone(),
                output: output.clone(),
                connection: connection.clone(),
                role: MirrorRole::NativeOwner,
            });
        }
        parser.callbacks_mut().mirrors.push(Mirror {
            device: device.clone(),
            close_token,
            output,
            connection,
            role: if independent {
                MirrorRole::NativeClient
            } else {
                MirrorRole::Shared
            },
        });
        Ok(())
    }

    pub(crate) fn take_closing_view(
        &self,
        device: &DeviceId,
        token: &RequestId,
    ) -> Option<ClosingView> {
        let mut parser = self.parser.lock();
        let mirrors = &mut parser.callbacks_mut().mirrors;
        let at = mirrors.iter().position(|mirror| {
            &mirror.device == device
                && &mirror.close_token == token
                && !mirror.connection.closed.load(Ordering::Acquire)
        })?;
        let mirror = mirrors.swap_remove(at);
        mirror.connection.closing_job.store(true, Ordering::Release);
        Some(ClosingView(mirror))
    }

    /// Available only after this viewer received its first frame from a supporting host.
    pub(crate) fn remote_close_token(&self) -> Option<RequestId> {
        self.parser.lock().callbacks().close_token.clone()
    }

    pub fn viewer_left(&self) {
        self.parser
            .lock()
            .callbacks_mut()
            .mirrors
            .retain(|m| !m.connection.closed.load(Ordering::Acquire));
    }

    pub fn hide(&mut self) -> Result<()> {
        if self.kind == "remote" && self.size != (0, 0) && self.alive.load(Ordering::Acquire) {
            // Signal the link helper without changing the parser holding the host's grid.
            self.master.resize(PtySize {
                rows: 0,
                cols: 0,
                pixel_width: 0,
                pixel_height: 0,
            })?;
            self.size = (0, 0);
        }
        Ok(())
    }

    /// The lock orders the host's kernel resize, grid marker, snapshot and subsequent output.
    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<()> {
        let size = (rows.max(2), cols.max(2));
        if self.size != size {
            let mut parser = self.parser.lock();
            // SIGWINCH can trigger an immediate repaint. Do not let the reader
            // process it against the old grid while the kernel has the new size.
            self.master.resize(PtySize {
                rows: size.0,
                cols: size.1,
                pixel_width: 0,
                pixel_height: 0,
            })?;
            // A linked viewer's PTY reports the space available locally, but its parser
            // must keep wrapping and scrolling at the dimensions chosen by the host.
            self.size = size;
            if !parser.callbacks().host_sized {
                parser.screen_mut().set_size(size.0, size.1);
                parser
                    .callbacks_mut()
                    .mirror_output(|| grid_marker(size).into());
            } else if !parser.callbacks().native_view {
                // A cell mirror can project immediately. A dedicated frontend is repainting.
                self.resized.store(0, Ordering::Release);
                return Ok(());
            }
            // A pane with something on it is drawn again once its app has repainted at the new
            // size. One that has painted nothing shows a placeholder, and its first frame must
            // not wait.
            if self.has_output() {
                // The first output at the new size can shorten the wait for a silent pane.
                self.dirty.store(false, Ordering::Release);
                // Output from before the resize is not the app's answer to it.
                self.quiet_since.store(0, Ordering::Release);
                self.resized.store(clock(), Ordering::Release);
            }
        }
        Ok(())
    }

    /// Sends a key to the program, showing its live output again: returns whether the pane was
    /// scrolled back, so that its view moved.
    pub fn key(&self, key: KeyEvent) -> Result<bool> {
        if !self.alive.load(Ordering::Acquire) {
            return Ok(false);
        }
        let (scrolled, application_cursor, keyboard) = {
            let mut parser = self.parser.lock();
            let scrolled = self.resume_view(parser.screen());
            parser.screen_mut().set_scrollback(0);
            (
                scrolled,
                parser.screen().application_cursor(),
                parser
                    .callbacks()
                    .keyboard_flags(parser.screen().alternate_screen())
                    != 0,
            )
        };
        let mut bytes = Vec::new();
        keys::write_key(&mut bytes, key, application_cursor, keyboard)?;
        self.send(bytes)?;
        Ok(scrolled)
    }

    /// Pastes into the program, showing its live output again: returns whether the pane was
    /// scrolled back, as `key` does.
    pub fn paste(&self, text: &str) -> Result<bool> {
        if !self.alive.load(Ordering::Acquire) {
            return Ok(false);
        }
        let (scrolled, bracketed) = {
            let mut parser = self.parser.lock();
            let scrolled = self.resume_view(parser.screen());
            parser.screen_mut().set_scrollback(0);
            (scrolled, parser.screen().bracketed_paste())
        };
        self.send(paste_bytes(text, bracketed))?;
        Ok(scrolled)
    }

    fn resume_view(&self, screen: &vt100::Screen) -> bool {
        let column = self.view_column.take();
        self.view_scroll.take().is_some() || column.is_some() || screen.scrollback() != 0
    }

    pub(crate) fn pan_key(&self, key: KeyEvent) -> bool {
        use crossterm::event::KeyCode;
        if self.kind != "remote" || key.modifiers != (KeyModifiers::ALT | KeyModifiers::SHIFT) {
            return false;
        }
        let fitted = self.fitted.borrow();
        let Some(view) = fitted.as_ref() else {
            return false;
        };
        let Some((left, max)) = view.columns() else {
            return false;
        };
        match key.code {
            KeyCode::Left | KeyCode::Right if max > 0 => {
                let at = self.view_column.get().unwrap_or(left).min(max);
                self.view_column.set(Some(if key.code == KeyCode::Left {
                    at.saturating_sub(8)
                } else {
                    (at + 8).min(max)
                }));
            }
            KeyCode::Up | KeyCode::Down if view.max_offset > 0 => {
                let at = self
                    .view_scroll
                    .get()
                    .unwrap_or(view.offset)
                    .min(view.max_offset);
                self.scroll_to(if key.code == KeyCode::Up {
                    at + 3
                } else {
                    at.saturating_sub(3)
                });
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn can_pan_view(&self) -> bool {
        self.fitted.borrow().as_ref().is_some_and(|view| {
            view.columns()
                .is_some_and(|(_, max)| max > 0 || view.max_offset > 0)
        })
    }

    fn codex_layout(&self, parser: &Parser, recognizable: impl FnOnce() -> bool) -> bool {
        self.kind == "codex"
            || (self.kind == "remote" && (parser.callbacks().codex_layout || recognizable()))
    }

    pub(crate) fn with_preview<T>(
        &self,
        parser: &Parser,
        body: ratatui::layout::Rect,
        read: impl FnOnce(&vt100::Screen) -> T,
    ) -> T {
        let (offset, column) = (self.view_scroll.get(), self.view_column.get());
        let live = parser.screen();
        let reading = self.reading.borrow();
        let source = reading
            .as_ref()
            .filter(|held| offset.is_some_and(|n| n > 0) && held.same_grid(live))
            .map_or(live, |held| held.screen());
        let mut preview = self.preview.borrow_mut();
        let revision = parser.revision();
        if preview.as_ref().is_none_or(|(rev, view)| {
            *rev != revision || !view.matches(body.height, body.width, offset, column)
        }) {
            let codex = self.codex_layout(parser, || view::recognizable_codex(source));
            *preview =
                view::FittedView::new(source, body.height, body.width, offset, column, codex)
                    .map(|view| (revision, view));
        }
        read(preview.as_ref().map_or(source, |(_, view)| &view.screen))
    }

    pub(crate) fn fit_screen(&self, parser: &mut Parser, body: ratatui::layout::Rect) {
        let mut fitted = self.fitted.borrow_mut();
        let (rows, cols) = parser.screen().size();
        if body.is_empty()
            || parser.callbacks().native_view
            || (rows == body.height && cols == body.width)
            || (self.kind != "remote" && rows <= body.height && cols <= body.width)
        {
            let previous = fitted.take();
            self.reading.borrow_mut().take();
            self.view_column.set(None);
            if self.view_scroll.take().is_some_and(|offset| offset > 0)
                && let Some(view) = previous
            {
                parser.screen_mut().set_scrollback(view.native_offset);
            }
            return;
        }
        let offset = self.view_scroll.get();
        let column = self.view_column.get();
        let mut reading = self.reading.borrow_mut();
        let live = parser.screen();
        let size = (body.height, body.width);
        let matches = fitted
            .as_ref()
            .is_some_and(|view| view.matches(body.height, body.width, offset, column));
        *fitted =
            if let (Some(at), Some(held)) = (offset.filter(|n| *n > 0), reading.as_deref_mut()) {
                if !held.same_grid(live) {
                    *held = view::ReadingScreen::new(live);
                }
                let codex = self.codex_layout(parser, || held.recognizable_codex());
                if matches && held.matches_layout(size, codex) {
                    return;
                }
                held.fit(size, at, column, codex)
            } else {
                reading.take();
                if matches && self.fitted_revision.get() == parser.revision() {
                    return;
                }
                let codex = self.codex_layout(parser, || view::recognizable_codex(live));
                view::FittedView::new(live, body.height, body.width, offset, column, codex)
            };
        if fitted
            .as_ref()
            .and_then(view::FittedView::columns)
            .is_none_or(|(_, max)| max == 0)
        {
            self.view_column.set(None);
        }
        self.fitted_revision.set(parser.revision());
    }

    pub(crate) fn with_view_screen<T>(
        &self,
        screen: &vt100::Screen,
        read: impl FnOnce(&vt100::Screen) -> T,
    ) -> T {
        read(
            self.fitted
                .borrow()
                .as_ref()
                .map_or(screen, |view| &view.screen),
        )
    }

    fn view_position(&self, column: u16, row: u16) -> Option<Position> {
        if self.reading.borrow().is_some() {
            return None;
        }
        self.fitted
            .borrow()
            .as_ref()
            .map_or(Some(Position::new(column, row)), |view| {
                view.source(column, row)
            })
    }

    pub(crate) fn selection(
        &self,
        body: ratatui::layout::Rect,
        screen: &vt100::Screen,
        x: u16,
        y: u16,
    ) -> crate::selection::Selection {
        let fitted = self.fitted.borrow();
        let displayed = fitted.as_ref().map_or(screen, |view| &view.screen);
        let mut selection = crate::selection::Selection::new(self.id, body, displayed, x, y);
        if let Some(view) = fitted.as_ref() {
            view.selection(&mut selection);
        }
        selection
    }

    pub(crate) fn scroll_range(&self, screen: &vt100::Screen) -> (usize, usize) {
        self.fitted.borrow().as_ref().map_or_else(
            || (screen.scrollback(), screen.history_rows()),
            |view| {
                (
                    self.view_scroll
                        .get()
                        .unwrap_or(view.offset)
                        .min(view.max_offset),
                    view.max_offset,
                )
            },
        )
    }

    fn set_scroll(&self, parser: &mut Parser, offset: usize, freeze: bool) {
        if let Some(view) = self.fitted.borrow().as_ref() {
            // The live scrollbar estimates the length of unvisited history. A drag
            // to the top still opens its very first row at this viewer's width.
            let at = if offset >= view.max_offset && view.max_offset > 0 {
                usize::MAX
            } else {
                offset.min(view.max_offset)
            };
            let was_scrolled = self.view_scroll.replace(Some(at)).is_some_and(|n| n > 0);
            parser.screen_mut().set_scrollback(0);
            let mut reading = self.reading.borrow_mut();
            if freeze && at > 0 {
                // A key can resume live output between paints. The old frozen map
                // still blocks mouse input until redraw, but a new scroll reads fresh rows.
                if reading.is_none() || !was_scrolled {
                    *reading = Some(Box::new(view::ReadingScreen::new(parser.screen())));
                }
            } else if reading.take().is_some() {
                self.fitted_revision.set(parser.revision().wrapping_sub(1));
            }
        } else {
            parser.screen_mut().set_scrollback(offset);
        }
    }

    pub fn scroll_to(&self, offset: usize) {
        self.set_scroll(&mut self.parser.lock(), offset, true);
    }

    pub fn mouse(&self, event: MouseEvent, column: u16, row: u16) -> Result<()> {
        let mut parser = self.parser.lock();
        if parser.screen().mouse_protocol_mode() == vt100::MouseProtocolMode::None
            || (event.modifiers.contains(KeyModifiers::SHIFT)
                && matches!(
                    event.kind,
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                ))
        {
            let (current, _) = self.scroll_range(parser.screen());
            match event.kind {
                MouseEventKind::ScrollUp => {
                    self.set_scroll(&mut parser, current.saturating_add(3), true)
                }
                MouseEventKind::ScrollDown => {
                    self.set_scroll(&mut parser, current.saturating_sub(3), true)
                }
                _ => {}
            }
            return Ok(());
        }
        let mode = parser.screen().mouse_protocol_mode();
        let encoding = parser.screen().mouse_protocol_encoding();
        if self.view_scroll.get().is_some()
            && event.kind == MouseEventKind::Down(MouseButton::Left)
            && self
                .fitted
                .borrow()
                .as_ref()
                .is_some_and(|view| view.tab_at(column, row))
        {
            // A newly selected chat starts live. A frozen header is safe to click
            // only while the application still shows those same buttons there.
            let unchanged = self.reading.borrow().as_ref().is_none_or(|held| {
                let live = parser.screen();
                held.same_grid(live)
                    && held
                        .screen()
                        .visible_rows()
                        .next()
                        .map(vt100::Row::as_slice)
                        == live.visible_rows().next().map(vt100::Row::as_slice)
            });
            if unchanged {
                self.reading.borrow_mut().take();
                self.view_scroll.set(None);
            }
        }
        let vertical = matches!(
            event.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        );
        let linked_wheel = self.kind == "remote" && vertical && event.modifiers.is_empty();
        if linked_wheel
            && self
                .fitted
                .borrow()
                .as_ref()
                .is_some_and(|view| view.scrolls_at(column, row))
        {
            let (current, maximum) = self.scroll_range(parser.screen());
            let next = match event.kind {
                MouseEventKind::ScrollUp => current.saturating_add(3).min(maximum),
                _ => current.saturating_sub(3),
            };
            if next != current {
                // The host cannot scroll between rows that only exist at this viewer's
                // width. Traverse those here, then pass the wheel to the actual app.
                self.set_scroll(&mut parser, next, false);
                return Ok(());
            }
            // Keep the viewport at this edge as the app repaints older or newer history.
            self.set_scroll(&mut parser, current, false);
        }
        drop(parser);
        if !self.alive.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut bytes = Vec::new();
        let source = if linked_wheel && self.reading.borrow().is_none() {
            self.fitted
                .borrow()
                .as_ref()
                .map_or(Some(Position::new(column, row)), |view| {
                    view.wheel_source(column, row)
                })
        } else {
            self.view_position(column, row)
        };
        let Some(source) = source else {
            return Ok(());
        };
        write_mouse(&mut bytes, event, source.x, source.y, mode, encoding)?;
        self.send(bytes)
    }

    /// Time until the pane can be drawn if its program writes nothing more.
    /// Drags and tab reveals at already-painted sizes wait only on synchronized updates.
    pub fn frame_hold(&self, sync_only: bool) -> Duration {
        let now = clock();
        let mut sync_wait = sync_remaining(self.sync.load(Ordering::Acquire), now);
        if !sync_wait.is_zero() {
            let mut parser = self.parser.lock();
            let callbacks = parser.callbacks_mut();
            sync_wait = sync_remaining(callbacks.sync.load(Ordering::Acquire), clock());
            // Arm under the parser lock so the end of the update cannot race the wait.
            callbacks.wake_on_sync_end = !sync_wait.is_zero();
        }
        if sync_only {
            sync_wait
        } else {
            sync_wait.max(self.resize_hold(now))
        }
    }

    /// Wait for the first repaint or a quiet period after the last burst. Later
    /// bursts can hold another frame until the overall resize deadline expires.
    fn resize_hold(&self, now: u64) -> Duration {
        let resized = self.resized.load(Ordering::Acquire);
        if resized == 0 {
            return Duration::ZERO;
        }
        let quiet_since = self.quiet_since.load(Ordering::Acquire);
        let since = |stamp: u64| Duration::from_millis(now.saturating_sub(stamp));
        let remaining = RESIZE_SETTLE_MAX.saturating_sub(since(resized));
        if self.kind == "remote" && !remaining.is_zero() {
            let parser = self.parser.lock();
            if parser.callbacks().native_view && parser.screen().size() != self.size {
                return remaining;
            }
        }
        let wait = if quiet_since == 0 {
            RESIZE_SILENT_MAX.saturating_sub(since(resized))
        } else {
            RESIZE_QUIET.saturating_sub(since(quiet_since))
        };
        if remaining.is_zero() || (quiet_since == 0 && wait.is_zero()) {
            self.resized.store(0, Ordering::Release);
        }
        remaining.min(wait)
    }

    /// Whether the program in this pane has painted anything yet: a visible character on its
    /// screen. Until it has, the pane is blank. Terminal setup (alternate screen, mouse modes,
    /// queries) and blanks paint nothing, and an agent can send them seconds before its first
    /// frame, for instance while a large saved chat loads.
    pub fn has_output(&self) -> bool {
        self.output.load(Ordering::Acquire)
    }

    /// Marks the pane as painted, for tests that put the program's output in `parser` directly.
    #[cfg(test)]
    pub fn mark_output(&self) {
        self.output.store(true, Ordering::Release);
    }

    /// Stamps output as the reader does, for tests that put the program's output in `parser`
    /// directly.
    #[cfg(test)]
    pub fn note_output(&self) {
        self.quiet_since.store(clock(), Ordering::Release);
    }

    /// The pane's subreaper supervisor/session leader (not the actual agent PID).
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// The foreground process group to inspect for an interactive agent during a checkpoint.
    pub fn foreground_group(&self) -> Option<libc::pid_t> {
        let group = self.master.process_group_leader()?;
        let supervisor = self.pid? as libc::pid_t;
        // The supervisor leads the terminal session. Its own group is never an agent.
        if group == supervisor || unsafe { libc::getsid(group) } != supervisor {
            return None;
        }
        Some(group)
    }

    pub(crate) fn pause_handoff_input(&mut self, paused: bool) {
        self.handoff_input_paused = paused;
        if paused {
            self.parser.lock().callbacks_mut().mirrors.clear();
        }
    }

    /// A receiver that lost its workspace store keeps the per-job claim until the waiter
    /// reports exit. Signaling once lets the window keep serving unrelated sessions.
    pub(crate) fn stop_unsaved_handoff(&mut self) {
        if self.handoff_input_paused {
            return;
        }
        self.pause_handoff_input(true);
        #[cfg(target_os = "linux")]
        signal_fd(&self.supervisor, libc::SIGTERM);
        #[cfg(not(target_os = "linux"))]
        self.supervisor.terminate();
    }

    /// Quiesce this pane on a worker. The pinned supervisor owns cleanup on both
    /// platforms; its exit is the boundary after which a checkpoint can be captured.
    pub(crate) fn stop_for_handoff(
        &self,
    ) -> io::Result<impl FnOnce() -> io::Result<()> + Send + use<>> {
        #[cfg(target_os = "linux")]
        let supervisor = self.supervisor.try_clone()?;
        #[cfg(not(target_os = "linux"))]
        let supervisor = self.supervisor.clone();
        Ok(move || {
            #[cfg(target_os = "linux")]
            {
                signal_fd(&supervisor, libc::SIGTERM);
                wait_readable(&supervisor, 5000)
            }
            #[cfg(not(target_os = "linux"))]
            {
                supervisor.terminate();
                supervisor.wait_for_handoff()
            }
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn shell_codex(&self) -> Option<crate::integration::ForegroundAgent> {
        if self.kind != "shell" {
            return None;
        }
        let (hint, captured) = self.parser.lock().callbacks().codex_title.clone()?;
        let group = captured?;
        if self.foreground_group() != Some(group) {
            return None;
        }
        let (pid, cwd) = crate::integration::macos::foreground_codex(group)?;
        let id = hint.resolve(&cwd, None)?;
        if self.foreground_group() != Some(group) {
            return None;
        }
        Some(crate::integration::ForegroundAgent {
            pid,
            kind: "codex",
            resume: crate::integration::ResumeUpdate::Selected(id),
            cwd: Some(cwd),
        })
    }

    /// Snapshot the parser's latest title even if its queued UI event is still pending on quit.
    pub fn codex_identity(&self) -> Option<String> {
        let captured = self.parser.lock().callbacks().codex_title.clone();
        match captured {
            Some((hint, Some(group)))
                if self.kind == "shell" && self.foreground_group() == Some(group) =>
            {
                hint.resolve(&self.launch_cwd, Some(group))
            }
            Some((hint, None)) if self.kind == "codex" => hint.resolve(&self.launch_cwd, None),
            _ if self.kind == "codex" => self.resume.clone(),
            _ => None,
        }
    }

    /// Queue bytes for the PTY without waiting on the child. A full queue means
    /// the pane's program has stopped reading, so the input is refused.
    fn send(&self, bytes: Vec<u8>) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let count = bytes.len();
        match self.input.try_send(Input::Bytes(bytes)) {
            Err(TrySendError::Full(_)) => {
                bail!("this pane's program is not reading input; dropped {count} bytes")
            }
            // The writer thread only stops once the PTY is gone.
            Ok(()) | Err(TrySendError::Disconnected(_)) => Ok(()),
        }
    }
}

/// Whether any cell of the screen holds a character that shows: a blank does not.
fn shows_text(screen: &vt100::Screen) -> bool {
    screen.has_text()
}

/// The bytes for one paste: bracketed when the app asked for it, with escape
/// bytes stripped so pasted text cannot escape the paste boundary.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + 12);
    if bracketed {
        bytes.extend_from_slice(b"\x1b[200~");
    }
    for segment in text.split('\u{1b}') {
        bytes.extend_from_slice(segment.as_bytes());
    }
    if bracketed {
        bytes.extend_from_slice(b"\x1b[201~");
    }
    bytes
}

fn write_mouse(
    writer: &mut impl Write,
    event: MouseEvent,
    column: u16,
    row: u16,
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
) -> std::io::Result<()> {
    use vt100::{MouseProtocolEncoding as Encoding, MouseProtocolMode as Mode};
    let button_number = |button| match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    if mode == Mode::None {
        return Ok(());
    }
    let (button, released) = match event.kind {
        MouseEventKind::Down(button) => (button_number(button), false),
        MouseEventKind::Up(button) if mode != Mode::Press => (button_number(button), true),
        MouseEventKind::Drag(button) if matches!(mode, Mode::ButtonMotion | Mode::AnyMotion) => {
            (32 + button_number(button), false)
        }
        MouseEventKind::Moved if mode == Mode::AnyMotion => (35, false),
        // X10 mode reports presses of buttons 1-3 only; a wheel step would read as a click.
        MouseEventKind::ScrollUp if mode != Mode::Press => (64, false),
        MouseEventKind::ScrollDown if mode != Mode::Press => (65, false),
        MouseEventKind::ScrollLeft if mode != Mode::Press => (66, false),
        MouseEventKind::ScrollRight if mode != Mode::Press => (67, false),
        _ => return Ok(()),
    };
    let modifiers = if mode == Mode::Press {
        0
    } else {
        4 * u16::from(event.modifiers.contains(KeyModifiers::SHIFT))
            + 8 * u16::from(event.modifiers.contains(KeyModifiers::ALT))
            + 16 * u16::from(event.modifiers.contains(KeyModifiers::CONTROL))
    };
    if encoding == Encoding::Sgr {
        let button = button + modifiers;
        let suffix = if released { 'm' } else { 'M' };
        return write!(
            writer,
            "\x1b[<{button};{};{}{suffix}",
            u32::from(column) + 1,
            u32::from(row) + 1
        );
    }
    let button = if released { 3 } else { button } + modifiers + 32;
    match encoding {
        Encoding::Default if column < 223 && row < 223 => writer.write_all(&[
            27,
            b'[',
            b'M',
            button as u8,
            column as u8 + 33,
            row as u8 + 33,
        ]),
        Encoding::Utf8 if column < 2015 && row < 2015 => {
            writer.write_all(b"\x1b[M")?;
            for value in [button, column + 33, row + 33] {
                let mut bytes = [0; 4];
                writer.write_all(
                    char::from_u32(u32::from(value))
                        .unwrap()
                        .encode_utf8(&mut bytes)
                        .as_bytes(),
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(target_os = "linux")]
pub(crate) struct ProcessStat {
    pub(crate) parent: u32,
    pub(crate) zombie: bool,
    pub(crate) start: u64,
}

#[cfg(target_os = "linux")]
pub(crate) fn process_stat(pid: u32) -> Result<ProcessStat> {
    let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
    // Linux comm is an arbitrary byte string and may itself contain ')'.
    let end = stat
        .iter()
        .rposition(|&b| b == b')')
        .context("invalid process stat")?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])?.split_ascii_whitespace();
    let state = fields.next().context("missing process state")?;
    let parent = fields.next().context("missing parent pid")?.parse()?;
    let start = fields
        .nth(17)
        .context("missing process start time")?
        .parse()?;
    Ok(ProcessStat {
        parent,
        zombie: state == "Z",
        start,
    })
}

/// Linux start ticks pin identities across process-ID reuse.
#[cfg(target_os = "linux")]
pub fn process_start(pid: u32) -> Result<u64> {
    Ok(process_stat(pid)?.start)
}

#[cfg(target_os = "linux")]
fn pidfd(pid: u32) -> Result<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Signal only the same live program we just identified in this pane.
#[cfg(target_os = "linux")]
pub fn request_exit(pid: u32, start: u64, group: libc::pid_t) -> bool {
    let Ok(fd) = pidfd(pid) else { return false };
    if process_start(pid).ok() != Some(start) || unsafe { libc::getpgid(pid as i32) } != group {
        return false;
    }
    signal_fd(&fd, libc::SIGTERM);
    true
}

#[cfg(target_os = "linux")]
fn signal_fd(fd: &OwnedFd, signal: i32) {
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        );
    }
}

#[cfg(target_os = "linux")]
fn wait_readable(fd: &OwnedFd, timeout: i32) -> std::io::Result<()> {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        match unsafe { libc::poll(&mut poll, 1, timeout) } {
            result if result > 0 => return Ok(()),
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the source supervisor is still running",
                ));
            }
            _ => (),
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

/// Signal immediate children only. This single-threaded subreaper never waits
/// concurrently with this scan, so those PIDs cannot be reused. As each ancestor
/// dies, even session-detached descendants become immediate children; SIGCHLD
/// wakes the cleanup loop to signal and reap the next generation. Never walk a
/// racy numeric-PID ancestry chain into an unrelated, reused process.
#[cfg(target_os = "linux")]
pub(crate) fn signal_descendants(parent: u32, signal: i32) {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{parent}/task")) else {
        return;
    };
    for task in tasks.flatten() {
        let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
            continue;
        };
        for child in children
            .split_whitespace()
            .filter_map(|pid| pid.parse::<u32>().ok())
        {
            let Ok(fd) = pidfd(child) else { continue };
            // Check ownership after pinning the signal target. Only this
            // supervisor can reap its children, and it does not reap during this scan.
            if !process_stat(child).is_ok_and(|stat| stat.parent == parent) {
                continue;
            }
            if signal == libc::SIGKILL {
                // Even newly adopted descendants get a TERM request before KILL.
                signal_fd(&fd, libc::SIGTERM);
            }
            signal_fd(&fd, signal);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub use posix::supervise;

/// Private, single-threaded pane/check-exec worker. The only extra process is this
/// subreaper. Its parent pidfd and signalfd block in poll: no idle wakeups.
///
/// `__pane --parent PID [--parent-start TICKS] -- PROGRAM ARGS...`
/// Non-direct parents must supply start ticks; direct parent identity is checked
/// before and after pidfd_open. Exact OsString command boundaries are preserved.
#[cfg(target_os = "linux")]
pub fn supervise(args: &[OsString]) -> Result<()> {
    let (parent, start, command) = pane_arguments(args)?;
    let direct = unsafe { libc::getppid() } as u32;
    if start.is_none() && direct != parent {
        bail!("non-direct pane parent requires --parent-start");
    }
    let expected = start.unwrap_or(process_start(parent)?);
    let parent_fd = pidfd(parent)?;
    if process_start(parent)? != expected
        || (start.is_none() && unsafe { libc::getppid() } as u32 != parent)
    {
        bail!("pane parent changed before supervision");
    }
    unsafe {
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    scheduling::apply_agent_priority();
    let mut mask = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    let mut old_mask = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    unsafe {
        libc::sigemptyset(&mut mask);
        for signal in [
            libc::SIGCHLD,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTTOU,
            libc::SIGTSTP,
        ] {
            libc::sigaddset(&mut mask, signal);
        }
        if libc::sigprocmask(libc::SIG_BLOCK, &mask, &mut old_mask) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    // A caller may ignore HUP/CHLD. Block first, then restore dispositions so
    // signalfd receives termination and children remain waitable.
    #[cfg(not(test))]
    unsafe {
        for signal in [
            libc::SIGCHLD,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
        ] {
            libc::signal(signal, libc::SIG_DFL);
        }
    }
    let signals = unsafe { libc::signalfd(-1, &mask, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) };
    if signals < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let signals = unsafe { OwnedFd::from_raw_fd(signals) };
    let executable = std::env::var_os("CRIT_BIN")
        .unwrap_or_else(|| format!("/proc/{}/exe", std::process::id()).into());
    // Nested check-exec supervisors retain the original pane lease identity.
    // Pane launches clear the inherited pane PID, so they always use this worker.
    let pane =
        std::env::var_os("CRIT_PANE_PID").unwrap_or_else(|| std::process::id().to_string().into());
    // This worker has no threads. Fork is necessary to set the real agent PID in
    // its environment without a shell wrapper or an extra process.
    let leader = unsafe { libc::fork() };
    if leader < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if leader == 0 {
        unsafe {
            libc::setpgid(0, 0);
            if libc::isatty(libc::STDIN_FILENO) == 1 {
                libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpid());
            }
            for signal in [
                libc::SIGCHLD,
                libc::SIGTERM,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTTOU,
                libc::SIGTTIN,
                libc::SIGTSTP,
            ] {
                libc::sigdelset(&mut old_mask, signal);
            }
            for signal in [
                libc::SIGCHLD,
                libc::SIGTERM,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTTOU,
                libc::SIGTTIN,
                libc::SIGTSTP,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            libc::sigprocmask(libc::SIG_SETMASK, &old_mask, std::ptr::null_mut());
        }
        drop(parent_fd);
        drop(signals);
        let error = std::process::Command::new(&command[0])
            .args(&command[1..])
            .env("CRIT_AGENT_PID", std::process::id().to_string())
            .env("CRIT_PANE_PID", pane)
            .env("CRIT_BIN", executable)
            .exec();
        eprintln!("crit: launching {:?}: {error}", command[0]);
        unsafe { libc::_exit(127) };
    }
    let me = std::process::id();
    let mut status = None;
    let mut closing = None;
    let mut killed = false;
    let mut interrupted = None;
    loop {
        // Reap all adopted orphans too. Leader exit starts cleanup, never an early
        // return: detached grandchildren are adopted here even after setsid().
        let mut children = true;
        loop {
            let mut child_status = 0;
            let child = unsafe { libc::waitpid(-1, &mut child_status, libc::WNOHANG) };
            if child > 0 {
                if child == leader {
                    status = Some(child_status);
                }
            } else {
                if child < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
                {
                    children = false;
                }
                break;
            }
        }
        if status.is_some() && closing.is_none() {
            closing = Some(Instant::now());
        }
        if !children {
            break;
        }
        if let Some(since) = closing {
            if !killed && since.elapsed() >= Duration::from_secs(2) {
                killed = true;
            }
            signal_descendants(me, if killed { libc::SIGKILL } else { libc::SIGTERM });
        }
        let timeout = closing.filter(|_| !killed).map_or(-1, |since| {
            Duration::from_secs(2)
                .saturating_sub(since.elapsed())
                .as_millis()
                .min(i32::MAX as u128) as i32
        });
        let mut fds = [
            libc::pollfd {
                fd: if closing.is_some() {
                    -1
                } else {
                    parent_fd.as_raw_fd()
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: signals.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if result < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            closing.get_or_insert_with(Instant::now);
        }
        if fds[0].revents != 0 {
            interrupted.get_or_insert(libc::SIGTERM);
            closing.get_or_insert_with(Instant::now);
        }
        let mut info = unsafe { std::mem::zeroed::<libc::signalfd_siginfo>() };
        while unsafe {
            libc::read(
                signals.as_raw_fd(),
                (&mut info as *mut libc::signalfd_siginfo).cast(),
                std::mem::size_of_val(&info),
            )
        } > 0
        {
            let signal = info.ssi_signo as i32;
            if matches!(
                signal,
                libc::SIGTERM | libc::SIGHUP | libc::SIGINT | libc::SIGQUIT
            ) {
                interrupted.get_or_insert(signal);
                closing.get_or_insert_with(Instant::now);
                signal_descendants(me, signal);
            }
        }
    }
    // Preserve real wait status, including signal termination, for portable-pty
    // and check exec. Signals received during forced close remain signals too.
    let status = status.unwrap_or(0);
    let signal = interrupted.or_else(|| libc::WIFSIGNALED(status).then(|| libc::WTERMSIG(status)));
    if let Some(signal) = signal {
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, signal);
            libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
            libc::raise(signal);
            libc::_exit(128 + signal);
        }
    }
    std::process::exit(libc::WEXITSTATUS(status));
}

fn pane_arguments(args: &[OsString]) -> Result<(u32, Option<u64>, &[OsString])> {
    let mut index = 0;
    let mut parent = None;
    let mut start = None;
    while index < args.len() && args[index] != "--" {
        let option = &args[index];
        index += 1;
        let value = args.get(index).context("missing pane option value")?;
        if option == "--parent" {
            parent = Some(
                value
                    .to_str()
                    .context("invalid parent PID")?
                    .parse::<u32>()?,
            );
        } else if option == "--parent-start" {
            start = Some(
                value
                    .to_str()
                    .context("invalid parent start")?
                    .parse::<u64>()?,
            );
        } else {
            bail!("unknown pane supervisor option {option:?}");
        }
        index += 1;
    }
    let parent = parent
        .filter(|pid| *pid > 1)
        .context("missing pane parent")?;
    let command = args
        .get(index + 1..)
        .filter(|args| !args.is_empty())
        .context("missing pane command after --")?;
    Ok((parent, start, command))
}

#[cfg(target_os = "linux")]
impl Drop for Session {
    fn drop(&mut self) {
        self.parser.lock().callbacks_mut().mirrors.clear();
        // A pidfd can never signal an unrelated process after PID reuse. The supervisor,
        // not the window, owns all descendant cleanup, including after its leader exits.
        signal_fd(&self.supervisor, libc::SIGTERM);
        if let Ok(fd) = self.supervisor.try_clone()
            && let Ok(reaper) = std::thread::Builder::new()
                .name(format!("pty-reap-{}", self.id))
                .spawn(move || {
                    let _ = wait_readable(&fd, -1);
                })
        {
            let mut reapers = REAPERS.lock();
            reapers.retain(|reaper| !reaper.is_finished());
            reapers.push(reaper);
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for Session {
    fn drop(&mut self) {
        self.parser.lock().callbacks_mut().mirrors.clear();
        if self.supervisor.terminate() {
            let mut reapers = REAPERS.lock();
            reapers.retain(|child| !child.is_reaped());
            reapers.push(self.supervisor.clone());
        }
    }
}

#[cfg(not(target_os = "linux"))]
static REAPERS: Mutex<Vec<Arc<posix::PaneChild>>> = Mutex::new(Vec::new());

#[cfg(target_os = "linux")]
static REAPERS: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Wait for supervisors to finish descendant cleanup before an orderly window exit.
pub fn join_reapers() {
    for reaper in std::mem::take(&mut *REAPERS.lock()) {
        #[cfg(not(target_os = "linux"))]
        reaper.until_reaped();
        #[cfg(target_os = "linux")]
        let _ = reaper.join();
    }
}

/// An abandoned child is still ours and unreaped: its PID cannot have been reused.
fn kill_and_reap(pid: Option<u32>) {
    if let Some(pid) = pid {
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
            loop {
                if libc::waitpid(pid as i32, std::ptr::null_mut(), 0) >= 0
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                {
                    break;
                }
            }
        }
    }
}

/// Body of a session's writer thread, the only place that blocks on the PTY: a
/// child that stops reading stalls this thread, never the UI or the reader. It
/// is never joined. It ends when the queue closes or the PTY rejects a write,
/// and it alone drops the writer, whose drop writes to the PTY.
fn write_pty(mut writer: Box<dyn Write + Send>, queue: Receiver<Input>) {
    // Apps often request both colors together. Query the renderer just once per
    // burst, while allowing a later request to pick up a terminal theme change.
    let mut palette: Option<(Instant, Option<kitty::WindowColors>)> = None;
    for input in queue {
        let written = match input {
            Input::Bytes(bytes) => writer.write_all(&bytes),
            Input::DefaultColor(query) => {
                let colors = match palette {
                    Some((when, colors)) if when.elapsed() < Duration::from_millis(500) => colors,
                    _ => {
                        let colors = kitty::window_colors();
                        palette = Some((Instant::now(), colors));
                        colors
                    }
                };
                let Some(colors) = colors else {
                    continue;
                };
                let mut reply = |code: u8, rgb: [u8; 3]| {
                    let [red, green, blue] = rgb.map(|component| u16::from(component) * 257);
                    write!(
                        writer,
                        "\x1b]{code};rgb:{red:04x}/{green:04x}/{blue:04x}\x1b\\"
                    )
                };
                match query {
                    ColorQuery::Foreground => reply(10, colors.foreground),
                    ColorQuery::Background => reply(11, colors.background),
                    ColorQuery::Both => {
                        reply(10, colors.foreground).and_then(|()| reply(11, colors.background))
                    }
                }
            }
        };
        if written.and_then(|()| writer.flush()).is_err() {
            break;
        }
    }
}

/// The origin of the millisecond stamps in `Responses::sync`.
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Milliseconds since `START`, plus one so that no stamp is the 0 that means "no update open".
fn clock() -> u64 {
    START.elapsed().as_millis() as u64 + 1
}

fn sync_remaining(stamp: u64, now: u64) -> Duration {
    if stamp == 0 {
        Duration::ZERO
    } else {
        SYNC_HOLD.saturating_sub(Duration::from_millis(now.saturating_sub(stamp)))
    }
}

pub struct Responses {
    input: SyncSender<Input>,
    keyboard: [KeyboardModes; 2],
    status: crate::program_status::Records,
    track_codex: bool,
    shell_pty: Option<OwnedFd>,
    // A shell can run multiple Codex processes over its lifetime. Record which job emitted
    // each title so a later foreground agent cannot inherit an earlier chat's identity.
    codex_title: Option<(codex_chat::Title, Option<libc::pid_t>)>,
    codex_changed: bool,
    /// The latest OSC 52 copy since the reader last looked.
    clipboard: Option<(Vec<u8>, Vec<u8>)>,
    /// When the app began the synchronized update it has not ended yet, as `clock` stamps it;
    /// 0 while none is open. The UI thread reads it to hold the pane's frame.
    sync: Arc<AtomicU64>,
    /// An open update has actually delayed a frame. Wake it once when the update ends.
    wake_on_sync_end: bool,
    /// Suppress replies and clipboard writes in a viewer: see `Session::spawn`.
    muted: bool,
    /// A new host has advertised the shared grid. Older hosts use the local PTY size.
    host_sized: bool,
    native_view: bool,
    codex_layout: bool,
    close_token: Option<RequestId>,
    /// Where the program's output goes besides the screen: see `Session::mirror`.
    mirrors: Vec<Mirror>,
}

impl Responses {
    fn new(input: SyncSender<Input>) -> Self {
        Self {
            input,
            track_codex: false,
            shell_pty: None,
            codex_title: None,
            codex_changed: false,
            keyboard: [KeyboardModes::default(); 2],
            status: Default::default(),
            clipboard: None,
            sync: Arc::new(AtomicU64::new(0)),
            wake_on_sync_end: false,
            muted: false,
            host_sized: false,
            native_view: false,
            codex_layout: false,
            close_token: None,
            mirrors: Vec::new(),
        }
    }

    /// The PTY reader and resizes share this queue under the parser lock. A slow viewer is
    /// disconnected rather than blocking either; an unmirrored pane never copies its output.
    fn mirror_output(&mut self, bytes: impl FnOnce() -> Arc<[u8]>) {
        let bytes = std::cell::LazyCell::new(bytes);
        self.mirrors.retain(|mirror| {
            mirror.role == MirrorRole::NativeOwner
                || mirror.output.try_send(Arc::clone(&bytes)).is_ok()
        });
    }

    fn keyboard_flags(&self, alternate_screen: bool) -> u16 {
        self.keyboard[usize::from(alternate_screen)].flags
    }
}

/// Kept inside DATA so older viewers can ignore this private OSC.
fn grid_marker((rows, cols): (u16, u16)) -> Vec<u8> {
    format!("\x1b]7502;grid;{rows};{cols}\x07").into_bytes()
}

struct MirrorConnection {
    socket: UnixStream,
    closed: AtomicBool,
    closing_job: AtomicBool,
    thread: Option<String>,
}

impl MirrorConnection {
    fn still_viewing(&self, responses: &Responses) -> bool {
        self.thread
            .as_ref()
            .zip(responses.codex_title.as_ref())
            .is_none_or(|(id, (title, _))| title.names(id))
    }

    fn end(&self, session: u64, tx: &SyncSender<Event>) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.socket.shutdown(Shutdown::Both);
            let _ = tx.send(Event::ViewClosed(session));
        }
    }
}

struct Mirror {
    device: DeviceId,
    close_token: RequestId,
    output: SyncSender<Arc<[u8]>>,
    connection: Arc<MirrorConnection>,
    role: MirrorRole,
}

#[derive(PartialEq, Eq)]
enum MirrorRole {
    Shared,
    NativeOwner,
    NativeClient,
}

/// Keeps the requester's stream alive while the host removes the actual pane.
pub(crate) struct ClosingView(Mirror);

impl ClosingView {
    /// When this was the host's last pane, keep its status dialer alive until the
    /// requester receives the acknowledgement and drops its viewer, or the link fails.
    pub(crate) fn wait_for_departure(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut socket = libc::pollfd {
            fd: self.0.connection.socket.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || self.0.connection.closed.load(Ordering::Acquire) {
                return;
            }
            let result = unsafe { libc::poll(&mut socket, 1, remaining.as_millis() as i32) };
            if result >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return;
            }
        }
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        if self.role != MirrorRole::NativeClient
            || !self.connection.closing_job.load(Ordering::Acquire)
        {
            let _ = self.connection.socket.shutdown(Shutdown::Both);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct KeyboardModes {
    flags: u16,
    stack: [u16; 16],
    depth: usize,
}

impl KeyboardModes {
    fn write_state(&self, out: &mut Vec<u8>) -> io::Result<()> {
        let mut states = self.stack[..self.depth].iter().chain([&self.flags]);
        if let Some(first) = states.next()
            && *first != 0
        {
            write!(out, "\x1b[={first}u")?;
        }
        for flags in states {
            write!(out, "\x1b[>{flags}u")?;
        }
        Ok(())
    }

    fn push(&mut self, flags: u16) {
        if self.depth == self.stack.len() {
            self.stack.copy_within(1.., 0);
            self.depth -= 1;
        }
        self.stack[self.depth] = self.flags;
        self.depth += 1;
        self.flags = flags;
    }

    fn pop(&mut self, count: usize) {
        if count > self.depth {
            self.depth = 0;
            self.flags = 0;
        } else {
            self.depth -= count;
            self.flags = self.stack[self.depth];
        }
    }
}

// Parsing runs under the pane's parser lock, so nothing here may block: replies
// are queued with `try_send` and dropped when the child is not reading.
impl vt100::Callbacks for Responses {
    fn terminal_reset(&mut self) {
        self.status.clear();
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, bytes: &[u8]) {
        if !self.track_codex && self.shell_pty.is_none() {
            return;
        }
        let Some(hint) = codex_chat::Title::parse(bytes) else {
            return;
        };
        // Reconnect to the newly selected thread after /new or /resume in either frontend.
        self.mirrors
            .retain(|m| m.connection.thread.as_ref().is_none_or(|id| hint.names(id)));
        let group = self
            .shell_pty
            .as_ref()
            .map(|fd| unsafe { libc::tcgetpgrp(fd.as_raw_fd()) });
        if group.is_some_and(|group| group <= 0) {
            return;
        }
        let next = Some((hint, group));
        if next != self.codex_title {
            self.codex_title = next;
            self.codex_changed = true;
        }
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, ty: &[u8], data: &[u8]) {
        // A linked program owns the host clipboard, not the viewer's.
        if self.muted {
            return;
        }
        // Clipboard queries intentionally keep the trait's no-op implementation.
        // Parsing must not write to stdout; the reader loop forwards the latest
        // copy once it has released the parser lock.
        self.clipboard = Some((ty.to_vec(), data.to_vec()));
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        first: Option<u8>,
        second: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let p = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        let keyboard = &mut self.keyboard[usize::from(screen.alternate_screen())];
        let reply = match (first, second, c) {
            (None, None, 'n') if p == 6 => {
                let (row, column) = screen.cursor_report_position();
                format!("\x1b[{};{}R", row + 1, column + 1).into_bytes()
            }
            (None, None, 'n') if p == 5 => b"\x1b[0n".to_vec(),
            (None, None, 'c') => b"\x1b[?62;22c".to_vec(),
            (Some(b'>'), None, 'c') => b"\x1b[>0;100;0c".to_vec(),
            (Some(b'>'), None, 'q') => b"\x1bP>|crit 0.1\x1b\\".to_vec(),
            (Some(b'?'), None, 'u') => format!("\x1b[?{}u", keyboard.flags).into_bytes(),
            (Some(b'>'), None, 'u') => {
                keyboard.push(p & 1);
                return;
            }
            (Some(b'<'), None, 'u') => {
                keyboard.pop(usize::from(p.max(1)));
                return;
            }
            (Some(b'='), None, 'u') => {
                let mode = params.get(1).and_then(|p| p.first()).copied().unwrap_or(1);
                keyboard.flags = match mode {
                    2 => keyboard.flags | (p & 1),
                    3 => keyboard.flags & !(p & 1),
                    _ => p & 1,
                };
                return;
            }
            // The app brackets a repaint of its screen; the UI holds its frame in between.
            // vt100 hands the mode over as unhandled, and no reply is due. Any parameter of
            // the list can be the mode, since the callback sees the whole list.
            (Some(b'?'), None, 'h' | 'l')
                if params.iter().any(|param| param.first() == Some(&2026)) =>
            {
                if c == 'h' {
                    // Only a begin that finds no update open counts, so an app that never ends
                    // its update cannot keep renewing the hold.
                    if self.sync.load(Ordering::Acquire) == 0 {
                        self.sync.store(clock(), Ordering::Release);
                    }
                } else {
                    self.sync.store(0, Ordering::Release);
                }
                return;
            }
            (Some(b'?'), Some(b'$'), 'p') => {
                let state = match p {
                    25 => {
                        if screen.hide_cursor() {
                            2
                        } else {
                            1
                        }
                    }
                    2004 => {
                        if screen.bracketed_paste() {
                            1
                        } else {
                            2
                        }
                    }
                    2026 => {
                        if self.sync.load(Ordering::Acquire) != 0 {
                            1
                        } else {
                            2
                        }
                    }
                    _ => 0,
                };
                format!("\x1b[?{p};{state}$y").into_bytes()
            }
            (None, None, 't') if p == 18 => {
                let (rows, cols) = screen.size();
                format!("\x1b[8;{rows};{cols}t").into_bytes()
            }
            _ => return,
        };
        if !self.muted {
            let _ = self.input.try_send(Input::Bytes(reply));
        }
    }

    fn unhandled_osc(&mut self, screen: &mut vt100::Screen, params: &[&[u8]]) {
        let input = match params {
            [b"7502", b"native"] if self.muted && !self.host_sized && self.close_token.is_none() => {
                self.native_view = true;
                return;
            }
            [b"7502", b"view", token] if self.muted && self.close_token.is_none() => {
                self.close_token = std::str::from_utf8(token).ok().and_then(|s| s.parse().ok());
                return;
            }
            [b"7502", b"layout", b"codex"] if self.muted => {
                self.codex_layout = true;
                return;
            }
            [b"7502", b"grid", rows, cols] if self.muted => {
                let dimension = |value: &[u8]| std::str::from_utf8(value).ok()?.parse::<u16>().ok();
                if let (Some(rows), Some(cols)) = (dimension(rows), dimension(cols))
                    && crate::link::stream::valid_size(rows, cols)
                {
                    self.host_sized = true;
                    if screen.size() != (rows, cols) {
                        screen.set_size(rows, cols);
                    }
                }
                return;
            }
            [b"7501", b"?"] => Input::Bytes(b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\".to_vec()),
            [b"7501", report] => {
                self.status.report(report);
                return;
            }
            [b"133", b"A", ..] => {
                self.status.prompt();
                return;
            }
            [b"11", b"?"] => Input::DefaultColor(ColorQuery::Background),
            [b"10", b"?"] => Input::DefaultColor(ColorQuery::Foreground),
            [b"10", b"?", b"?"] => Input::DefaultColor(ColorQuery::Both),
            _ => return,
        };
        if !self.muted {
            let _ = self.input.try_send(input);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The unit-test harness has its own main thread. Relay process-directed
    // termination to the fixture thread, whose signalfd blocks and consumes it.
    #[cfg(target_os = "linux")]
    static FIXTURE_THREAD: AtomicU64 = AtomicU64::new(0);
    #[cfg(target_os = "linux")]
    extern "C" fn fixture_signal(signal: i32) {
        unsafe {
            libc::pthread_kill(
                FIXTURE_THREAD.load(Ordering::Relaxed) as libc::pthread_t,
                signal,
            );
        }
    }

    #[test]
    fn supervisor_process_fixture() {
        let Ok(args) = std::env::var("CRIT_PANE_TEST_ARGS") else {
            return;
        };
        if std::env::var_os("CRIT_PANE_TEST_TTY").is_some() {
            unsafe {
                assert!(libc::dup2(3, libc::STDOUT_FILENO) >= 0);
                assert!(libc::dup2(3, libc::STDERR_FILENO) >= 0);
                libc::close(3);
            }
        }
        #[cfg(target_os = "linux")]
        {
            FIXTURE_THREAD.store(unsafe { libc::pthread_self() } as u64, Ordering::Relaxed);
            unsafe {
                let mut mask = std::mem::zeroed::<libc::sigset_t>();
                libc::sigemptyset(&mut mask);
                for signal in [
                    libc::SIGCHLD,
                    libc::SIGTERM,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                ] {
                    libc::sigaddset(&mut mask, signal);
                }
                // A termination can arrive immediately after the PTY is spawned.
                // Block before installing the relay, or it can signal itself forever.
                assert_eq!(
                    libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()),
                    0
                );
                for signal in [
                    libc::SIGCHLD,
                    libc::SIGTERM,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                ] {
                    libc::signal(signal, fixture_signal as *const () as libc::sighandler_t);
                }
            }
        }
        let args: Vec<String> = serde_json::from_str(&args).unwrap();
        supervise(&args.into_iter().map(OsString::from).collect::<Vec<_>>()).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn fixture_command(parent: u32, script: &str, file: &Path) -> std::process::Command {
        let args = vec![
            "--parent".to_owned(),
            parent.to_string(),
            "--parent-start".to_owned(),
            process_start(parent).unwrap().to_string(),
            "--".to_owned(),
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            "pane-fixture".to_owned(),
            file.to_string_lossy().into_owned(),
        ];
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "terminal::tests::supervisor_process_fixture",
                "--nocapture",
            ])
            .env("CRIT_PANE_TEST_ARGS", serde_json::to_string(&args).unwrap())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        command
    }

    #[cfg(target_os = "linux")]
    fn await_fixture_pid(file: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = std::fs::read_to_string(file)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "descendant fixture did not start"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    fn await_fixture_exit(child: &mut std::process::Child) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                // Kill the supervised command, not the subreaper, on test failure.
                signal_descendants(child.id(), libc::SIGKILL);
                panic!("supervisor failed to finish descendant cleanup");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    const DETACHED_IGNORING_CHILD: &str = r#"setsid /bin/sh -c 'trap "" HUP TERM; printf "pane)\377" > /proc/self/comm; echo $$ > "$1"; while :; do sleep 60; done' pane-detached "$1" &
           while [ ! -s "$1" ]; do sleep 0.01; done;"#;

    #[cfg(target_os = "linux")]
    #[test]
    fn leader_exit_reaps_detached_signal_ignoring_grandchildren() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("child");
        let mut unrelated = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let script = format!("{DETACHED_IGNORING_CHILD} exit 37");
        let mut supervisor = fixture_command(std::process::id(), &script, &file)
            .spawn()
            .unwrap();
        let descendant = await_fixture_pid(&file);
        let status = await_fixture_exit(&mut supervisor);
        assert_eq!(
            status.code(),
            Some(37),
            "leader exit status must survive cleanup"
        );
        assert!(
            process_start(descendant).is_err(),
            "detached child must be reaped"
        );
        let untouched = unrelated.try_wait().unwrap().is_none();
        let _ = unrelated.kill();
        let _ = unrelated.wait();
        assert!(
            untouched,
            "cleanup must not signal an unrelated sibling process"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn supervisor_term_reaps_ignored_signals_and_detached_sessions() {
        use std::os::unix::process::ExitStatusExt;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("child");
        let script = format!("{DETACHED_IGNORING_CHILD} trap '' HUP TERM; wait");
        let mut supervisor = fixture_command(std::process::id(), &script, &file)
            .spawn()
            .unwrap();
        let descendant = await_fixture_pid(&file);
        signal_fd(&pidfd(supervisor.id()).unwrap(), libc::SIGTERM);
        let status = await_fixture_exit(&mut supervisor);
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert!(
            process_start(descendant).is_err(),
            "TERM-ignoring child must be reaped"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn killed_parent_triggers_cleanup_without_terminal_hangup() {
        use std::os::unix::process::ExitStatusExt;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("child");
        let mut parent = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let script = format!("{DETACHED_IGNORING_CHILD} trap '' HUP TERM; wait");
        let mut supervisor = fixture_command(parent.id(), &script, &file)
            .spawn()
            .unwrap();
        let descendant = await_fixture_pid(&file);
        parent.kill().unwrap();
        parent.wait().unwrap();
        let status = await_fixture_exit(&mut supervisor);
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert!(
            process_start(descendant).is_err(),
            "parent death must reap detached child"
        );
    }

    fn response_parser() -> (Parser, Receiver<Input>) {
        let (input, queue) = std::sync::mpsc::sync_channel(INPUT_QUEUE);
        (
            Parser::new_with_callbacks(24, 80, 32, Responses::new(input)),
            queue,
        )
    }

    #[test]
    fn status_queries_resets_and_oversized_fragmented_reports_are_bounded() {
        use crate::program_status::State;
        let (mut parser, queue) = response_parser();
        parser.process(b"\x1b]7501;?\x07");
        let Input::Bytes(reply) = queue.try_recv().unwrap() else {
            panic!("expected a fixed reply")
        };
        assert_eq!(reply, b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\");
        parser.process(b"\x1b]75");
        parser.process(b"01;state=working\x07\x1b[?1049h");
        assert!(parser.callbacks_mut().status.current().unwrap().state == State::Working);
        parser.process(b"\x1b]750");
        parser.process(b"1;state=clear:ignored=");
        for _ in 0..5 {
            parser.process(&[b'x'; 1024]);
        }
        parser.process(b"\x07safe-text");
        assert!(parser.screen().contents().contains("safe-text"));
        assert!(parser.callbacks_mut().status.current().unwrap().state == State::Working);
        parser.process(b"\x1b[?1049l\x1b]133;A\x07");
        assert!(parser.callbacks_mut().status.current().is_none());
        parser.process(b"\x1b]7501;state=error\x07\x1b[!p");
        assert!(parser.callbacks_mut().status.current().unwrap().state == State::Error);
        parser.process(b"\x1bc");
        assert!(parser.callbacks_mut().status.current().is_none());
    }

    #[test]
    fn codex_titles_survive_split_reads_and_follow_chat_switches() {
        let (mut parser, _) = response_parser();
        parser.callbacks_mut().track_codex = true;
        let a = "01a2344b-ab39-7823-be7c-63d86de42a86";
        let b = "01a2344c-4969-78ee-9ac9-90379a2a5401";
        parser.process(b"\x1b]0;cod");
        parser.process(format!("ex | {a}\x07").as_bytes());
        assert_eq!(
            parser.callbacks().codex_title,
            Some((codex_chat::Title::Exact(a.into()), None))
        );
        parser.callbacks_mut().codex_changed = false;
        parser.process(b"\x1b]0;unrelated shell title\x07");
        assert!(!parser.callbacks().codex_changed);
        parser.process(format!("\x1b]2;codex | {}...\x1b\\", &b[..29]).as_bytes());
        assert!(parser.callbacks().codex_changed);
        assert_eq!(
            parser.callbacks().codex_title,
            Some((codex_chat::Title::Prefix(b[..29].into()), None))
        );
    }

    /// Everything the parser has queued for the child so far, in order.
    fn queued(queue: &Receiver<Input>) -> Vec<u8> {
        queue
            .try_iter()
            .flat_map(|input| match input {
                Input::Bytes(bytes) => bytes,
                Input::DefaultColor(_) => Vec::new(),
            })
            .collect()
    }

    fn spawn_program(program: &str, args: &[&str], tx: SyncSender<Event>) -> Session {
        Session::spawn(
            1,
            "shell",
            None,
            Path::new("/"),
            Path::new("/unused.sock"),
            tx,
            24,
            80,
            Some((program.into(), args.iter().map(|&arg| arg.into()).collect())),
            false,
            None,
        )
        .unwrap()
    }

    #[test]
    fn keyboard_protocol_stacks_follow_main_and_alternate_screens() {
        let (mut parser, queue) = response_parser();
        parser.process(
            b"\x1b[=1u\x1b[?u\
              \x1b[?1049h\x1b[?u\x1b[>1u\x1b[?u\
              \x1b[?1049l\x1b[?u\x1b[<u\x1b[?u\
              \x1b[?1049h\x1b[?u\x1b[<u\x1b[?u",
        );
        assert_eq!(
            queued(&queue),
            b"\x1b[?1u\x1b[?0u\x1b[?1u\x1b[?1u\x1b[?0u\x1b[?1u\x1b[?0u"
        );
    }

    #[test]
    fn keyboard_stack_overflow_evicts_oldest_saved_mode() {
        let (mut parser, queue) = response_parser();
        parser.process(b"\x1b[=1u\x1b[>0u");
        for _ in 0..16 {
            parser.process(b"\x1b[>1u");
        }
        parser.process(b"\x1b[<16u\x1b[?u");
        assert_eq!(queued(&queue), b"\x1b[?0u");
    }

    #[test]
    fn keyboard_stack_underflow_resets_flags() {
        let (mut parser, queue) = response_parser();
        parser.process(b"\x1b[=1u\x1b[<u\x1b[?u");
        assert_eq!(queued(&queue), b"\x1b[?0u");
    }

    #[test]
    fn cpr_reports_last_column_while_wrap_pending() {
        let (mut parser, queue) = response_parser();
        parser.process("x".repeat(80).as_bytes());
        assert_eq!(parser.screen().cursor_position(), (0, 80));
        parser.process(b"\x1b[6n");
        assert_eq!(queued(&queue), b"\x1b[1;80R");
    }

    #[test]
    fn cursor_addressing_and_reports_follow_the_active_origin() {
        let (mut parser, queue) = response_parser();
        parser.process(b"\x1b[5;8r\x1b[?6h\x1b[2;3f\x1b[6n");
        assert_eq!(parser.screen().cursor_position(), (5, 2));
        assert_eq!(queued(&queue), b"\x1b[2;3R");
        parser.process(b"\x1b[99d\x1b[6n");
        assert_eq!(parser.screen().cursor_position(), (7, 2));
        assert_eq!(queued(&queue), b"\x1b[4;3R");
    }

    #[test]
    fn synchronized_output_is_advertised_and_tracked() {
        let (mut parser, queue) = response_parser();
        let stamp = |parser: &Parser| parser.callbacks().sync.load(Ordering::Acquire);
        // Supported from the start, with no update open.
        parser.process(b"\x1b[?2026$p");
        assert_eq!(queued(&queue), b"\x1b[?2026;2$y");
        assert!(sync_remaining(stamp(&parser), clock()).is_zero());

        parser.process(b"\x1b[?2026h\x1b[?2026$p");
        assert_eq!(queued(&queue), b"\x1b[?2026;1$y");
        let begun = stamp(&parser);
        assert_eq!(sync_remaining(begun, begun), SYNC_HOLD);
        // A begin while an update is open keeps its stamp, so an app that never ends its
        // update cannot keep renewing the hold.
        parser.callbacks().sync.store(5, Ordering::Release);
        parser.process(b"\x1b[?2026h");
        assert_eq!(stamp(&parser), 5);
        // The hold runs out once the update is `SYNC_HOLD` old.
        assert_eq!(sync_remaining(5, 5 + 99), Duration::from_millis(1));
        assert!(sync_remaining(5, 5 + 100).is_zero());

        parser.process(b"\x1b[?2026l\x1b[?2026$p");
        assert_eq!(queued(&queue), b"\x1b[?2026;2$y");
        assert!(sync_remaining(stamp(&parser), clock()).is_zero());

        // The mode may sit anywhere in a list of private modes.
        parser.process(b"\x1b[?25;2026h");
        assert_ne!(stamp(&parser), 0);
        parser.process(b"\x1b[?25;2026l");
        assert_eq!(stamp(&parser), 0);
        // Setting and resetting the mode send no reply of their own.
        assert!(queue.try_recv().is_err());
    }

    #[test]
    fn resize_settles_until_the_app_repaints_or_goes_quiet() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program("/bin/sh", &["-c", "printf ready; exec sleep 30"], tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.has_output() {
            assert!(Instant::now() < deadline, "the program never painted");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The reader stamps the output it processes, before the pane counts as painted.
        assert_ne!(session.quiet_since.load(Ordering::Acquire), 0);
        // Nothing waits until the pane changes size, and its own size is no change.
        assert!(session.resize_hold(clock()).is_zero());
        session.resize(24, 80).unwrap();
        assert!(session.resize_hold(clock()).is_zero());
        // A resize waits for the app's answer: what it wrote before is not one.
        session.resize(10, 40).unwrap();
        assert_eq!(session.quiet_since.load(Ordering::Acquire), 0);
        assert!(!session.resize_hold(clock()).is_zero());
        // Once its output has been quiet the pane is drawn.
        session.note_output();
        std::thread::sleep(Duration::from_millis(40));
        assert!(session.resize_hold(clock()).is_zero());
        // Each resize starts a new wait.
        session.resize(12, 50).unwrap();
        assert_eq!(session.quiet_since.load(Ordering::Acquire), 0);
        assert!(!session.resize_hold(clock()).is_zero());

        // The wait at `now`, for a resize stamped 1000 and the app's last output since (0: none).
        let waits = |session: &Session, quiet_since: u64, now: u64| {
            session.resized.store(1_000, Ordering::Release);
            session.quiet_since.store(quiet_since, Ordering::Release);
            session.resize_hold(now).as_millis()
        };
        // An app that has not answered is waited for, but `sleep` and `cat` never will.
        assert_eq!(waits(&session, 0, 1_000), 80);
        assert_eq!(waits(&session, 0, 1_000 + 79), 1);
        assert_eq!(waits(&session, 0, 1_000 + 80), 0);
        // Such an app is forgotten, and its later output holds nothing.
        assert_eq!(session.resized.load(Ordering::Acquire), 0);
        session.quiet_since.store(1_200, Ordering::Release);
        assert!(session.resize_hold(1_200).is_zero());
        // Output is waited out until it has been quiet for 30 ms.
        assert_eq!(waits(&session, 1_010, 1_010), 30);
        assert_eq!(waits(&session, 1_010, 1_010 + 29), 1);
        assert_eq!(waits(&session, 1_010, 1_010 + 30), 0);
        // The app's next pass, as OMP's settle pass 140 ms on, is waited out the same way.
        session.quiet_since.store(1_150, Ordering::Release);
        assert!(!session.resize_hold(1_150).is_zero());
        assert!(!session.resize_hold(1_150 + 29).is_zero());
        assert!(session.resize_hold(1_150 + 30).is_zero());
        // An app that never stops writing is let through 400 ms after the resize.
        assert_eq!(waits(&session, 1_399, 1_399), 1);
        assert_eq!(waits(&session, 1_399, 1_400), 0);
        assert_eq!(session.resized.load(Ordering::Acquire), 0);
        // Without a resize there is nothing to wait for.
        session.quiet_since.store(1_400, Ordering::Release);
        assert!(session.resize_hold(1_400).is_zero());
    }

    #[test]
    fn resize_before_first_paint_does_not_settle() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program("/bin/sleep", &["30"], tx);
        // A pane that has painted nothing shows a placeholder; its first frame must not wait.
        session.resize(10, 40).unwrap();
        assert!(session.resize_hold(clock()).is_zero());
        assert!(session.frame_hold(false).is_zero());
        session.mark_output();
        session.resize(12, 50).unwrap();
        assert!(!session.resize_hold(clock()).is_zero());
        assert!(!session.frame_hold(false).is_zero());
    }

    #[test]
    fn resizing_an_idle_linked_view_projects_immediately_at_its_own_size() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program("/bin/sleep", &["30"], tx);
        {
            let mut parser = session.parser.lock();
            parser.callbacks_mut().muted = true;
            parser.process(b"\x1b]7502;grid;66;282\x07hello");
        }
        session.mark_output();
        session.resize(42, 179).unwrap();
        assert_eq!(session.parser.lock().screen().size(), (66, 282));
        assert!(session.frame_hold(false).is_zero());
    }

    #[test]
    fn native_view_waits_for_the_actual_resize_without_rewrapping_a_stale_frame() {
        let (tx, _) = std::sync::mpsc::sync_channel(0);
        let mut session = spawn_program("/bin/sleep", &["30"], tx);
        session.kind = "remote".into();
        {
            let mut parser = session.parser.lock();
            parser.callbacks_mut().muted = true;
            parser.process(crate::link::stream::NATIVE_VIEW);
            parser.process(&grid_marker((24, 80)));
            parser.process(b"Original native layout");
        }
        session.mark_output();
        session.resize(18, 47).unwrap();
        let start = session.resized.load(Ordering::Acquire);
        // Output at the old size can arrive while the resize is still crossing the link.
        session.quiet_since.store(start + 10, Ordering::Release);
        assert!(session.resize_hold(start + 120) > Duration::ZERO);
        let body = ratatui::layout::Rect::new(0, 0, 47, 18);
        {
            let mut parser = session.parser.lock();
            assert_eq!(parser.screen().size(), (24, 80));
            session.fit_screen(&mut parser, body);
            assert!(session.fitted.borrow().is_none());
            parser.process(&grid_marker((18, 47)));
        }
        session.quiet_since.store(start + 140, Ordering::Release);
        assert!(session.resize_hold(start + 180).is_zero());
    }

    #[test]
    fn only_the_host_can_resize_the_pty_even_with_multiple_or_hidden_viewers() {
        use crate::link::stream::{DATA, RESIZE, read_frame, resize_frame, write_frame};

        let (tx, events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program(
            "/bin/sh",
            &["-c", "read -r line; stty size; exec sleep 30"],
            tx.clone(),
        );
        session.resize(24, 80).unwrap();
        {
            let mut parser = session.parser.lock();
            parser.process(&b"older line\r\n".repeat(40));
            parser.process(b"\x1b[2J\x1b[Hbefore");
            parser.screen_mut().set_scrollback(5);
        }
        let timeout = Duration::from_secs(5);
        let attach = |session: &mut Session, size| {
            let (socket, peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(timeout)).unwrap();
            let device = "1".repeat(32).parse().unwrap();
            session
                .mirror(&device, size, socket, tx.clone(), None)
                .unwrap();
            peer
        };
        let data = |peer: &UnixStream| {
            let mut bytes = Vec::new();
            assert_eq!(read_frame(peer, &mut bytes).unwrap(), Some(DATA));
            bytes
        };
        let detached = |session: &mut Session, peer| {
            drop(peer);
            loop {
                if matches!(events.recv_timeout(timeout).unwrap(), Event::ViewClosed(1)) {
                    session.viewer_left();
                    break;
                }
            }
        };

        let narrow = attach(&mut session, (30, 60));
        let snapshot = data(&narrow);
        let mut screen = vt100::Parser::new(24, 80, 0);
        screen.process(snapshot.strip_prefix(b"\x1b]7502;grid;24;80\x07").unwrap());
        assert_eq!(screen.screen().contents(), "before");
        assert_eq!(session.parser.lock().screen().scrollback(), 5);

        let short = attach(&mut session, (14, 180));
        assert!(data(&short).starts_with(b"\x1b]7502;grid;24;80\x07"));
        session.resize(35, 110).unwrap();
        for peer in [&short, &narrow] {
            assert_eq!(data(peer), b"\x1b]7502;grid;35;110\x07");
        }

        session.hide().unwrap();
        // Both older clients still send sizes on tab switches and window resizes.
        write_frame(&short, DATA, &[]).unwrap();
        write_frame(&narrow, RESIZE, &resize_frame(50, 220)).unwrap();
        write_frame(&short, RESIZE, &resize_frame(14, 90)).unwrap();
        detached(&mut session, narrow);
        // Read the kernel's actual size from the running child, after the resize frames.
        write_frame(&short, DATA, b"\n").unwrap();
        let mut answer = Vec::new();
        while !answer.windows(6).any(|s| s == b"35 110") {
            answer.extend(data(&short));
        }
        detached(&mut session, short);
        // No layout pass: the pane could now be hidden in a different project.
        let pty = session.master.get_size().unwrap();
        assert_eq!((pty.rows, pty.cols), (35, 110));
        assert_eq!(session.parser.lock().screen().size(), (35, 110));
    }

    #[test]
    fn native_view_input_and_resizes_reach_only_its_frontend_and_detach_keeps_the_owner() {
        use crate::link::stream::{
            DATA, NATIVE_VIEW, RESIZE, read_frame, resize_frame, write_frame,
        };
        let (events, incoming) = std::sync::mpsc::sync_channel(32);
        let mut owner = spawn_program("/bin/cat", &[], events.clone());
        let (silent, _) = std::sync::mpsc::sync_channel(0);
        let mut client = spawn_program(
            "/bin/sh",
            &["-c", "read -r line; stty size; exec sleep 30"],
            silent,
        );
        client.resize(18, 52).unwrap();
        let client_alive = client.alive.clone();
        let (local, peer) = UnixStream::pair().unwrap();
        let device = "1".repeat(32).parse().unwrap();
        let timeout = Duration::from_secs(5);
        peer.set_read_timeout(Some(timeout)).unwrap();
        owner
            .mirror(&device, (2, 2), local, events, Some(client))
            .unwrap();
        let mut frame = Vec::new();
        assert_eq!(read_frame(&peer, &mut frame).unwrap(), Some(DATA));
        assert!(
            frame
                .strip_prefix(NATIVE_VIEW)
                .unwrap()
                .starts_with(b"\x1b]7502;grid;18;52\x07")
        );
        owner.resize(40, 165).unwrap();
        write_frame(&peer, RESIZE, &resize_frame(25, 64)).unwrap();
        write_frame(&peer, DATA, b"typed-on-viewer\n").unwrap();
        let mut received = Vec::new();
        while !received.windows(5).any(|text| text == b"25 64") {
            assert_eq!(read_frame(&peer, &mut frame).unwrap(), Some(DATA));
            received.extend_from_slice(&frame);
        }
        assert!(!received.windows(6).any(|text| text == b"40;165"));
        assert!(
            !owner
                .parser
                .lock()
                .screen()
                .contents()
                .contains("typed-on-viewer")
        );
        let size = owner.master.get_size().unwrap();
        assert_eq!((size.rows, size.cols), (40, 165));
        drop(peer);
        loop {
            if matches!(
                incoming.recv_timeout(timeout).unwrap(),
                Event::ViewClosed(1)
            ) {
                break;
            }
        }
        owner.viewer_left();
        let deadline = Instant::now() + timeout;
        while client_alive.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "detached frontend survived");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(owner.alive.load(Ordering::Acquire));
    }

    #[test]
    fn attaching_mid_dialog_replays_both_buffers_scroll_regions_and_keyboard_stacks() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program("/bin/sleep", &["30"], tx.clone());
        session.resize(8, 26).unwrap();
        {
            let mut host = session.parser.lock();
            host.process(b"chat above\x1b[8;1Hprompt below\x1b[2;7r\x1b[?6h\x1b[3;5H\x1b[31m\x1b[=1u\x1b[>0u");
            host.process(b"\x1b[?1049hpicker\x1b[8;1Hfooter\x1b[2;6r\x1b[?6h\x1b[3;3H\x1b[32m\x1b7\x1b[4;7H\x1b[?7l\x1b[>1u\x1b[>0u");
        }
        let (socket, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        session
            .mirror(&"1".repeat(32).parse().unwrap(), (5, 18), socket, tx, None)
            .unwrap();
        let mut snapshot = Vec::new();
        assert_eq!(
            crate::link::stream::read_frame(&peer, &mut snapshot).unwrap(),
            Some(crate::link::stream::DATA)
        );
        let (mut viewer, _input) = response_parser();
        viewer.callbacks_mut().muted = true;
        viewer.process(&snapshot);
        let mut host = session.parser.lock();
        for update in [
            &b""[..],
            b"\x1b[<u\x1b[1;1HX\x1b[5;1Hone\r\ntwo\r\nthree",
            b"\x1b8selected",
            b"\x1b[?1049l\x1b[<uagain",
            b"\x1b[6;1Hscroll\r\nnext",
            b"\x1b[?47h\x1b8back",
        ] {
            host.process(update);
            viewer.process(update);
            let reference = host.screen();
            let shown = viewer.screen();
            assert_eq!(
                shown.cursor_report_position(),
                reference.cursor_report_position()
            );
            assert_eq!(shown.cursor_position(), reference.cursor_position());
            assert_eq!(shown.alternate_screen(), reference.alternate_screen());
            for (a, b) in shown.visible_rows().zip(reference.visible_rows()) {
                assert_eq!(a.as_slice(), b.as_slice(), "after {update:?}");
            }
            for alternate in [false, true] {
                assert_eq!(
                    viewer.callbacks().keyboard_flags(alternate),
                    host.callbacks().keyboard_flags(alternate)
                );
            }
        }
    }

    #[test]
    fn huge_insert_and_scroll_counts_return_promptly() {
        // the counts past the row or the scroll region change nothing, but
        // used to be looped over: ICH alone took over a second
        let run = |ops: &[u8]| {
            let mut parser = vt100::Parser::new(24, 80, 0);
            parser.process(b"top\r\nsome text\x1b[1;2H");
            let start = std::time::Instant::now();
            parser.process(ops);
            (parser.screen().contents_formatted(), start.elapsed())
        };
        let (expected, _) = run(b"\x1b[80@\x1b[24L\x1b[24T");
        let (screen, elapsed) = run(b"\x1b[65535@\x1b[65535L\x1b[65535T");
        assert_eq!(screen, expected);
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "{elapsed:?}"
        );
    }

    #[test]
    fn mouse_over_a_fitted_right_aligned_control_reaches_its_pty_cell() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program("/bin/sleep", &["30"], tx);
        let (input, bytes) = std::sync::mpsc::sync_channel(2);
        session.input = input;
        {
            let mut parser = session.parser.lock();
            parser.screen_mut().set_size(9, 20);
            parser.process(b"\x1b[?1000h\x1b[?1006h\x1b[9;1HP> \x1b[9;17H[OK]\x1b[9;4H");
            session.fit_screen(&mut parser, ratatui::layout::Rect::new(0, 0, 10, 3));
        }
        session
            .mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 7,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                },
                7,
                2,
            )
            .unwrap();
        assert!(matches!(bytes.try_recv(), Ok(Input::Bytes(report)) if report == b"\x1b[<0;18;9M"));
    }

    #[test]
    fn panning_a_dense_linked_grid_keeps_mouse_coordinates_and_the_preview_independent() {
        use crossterm::event::KeyCode;
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program("/bin/sleep", &["30"], tx);
        let (input, bytes) = std::sync::mpsc::sync_channel(8);
        session.input = input;
        session.kind = "remote".into();
        let body = ratatui::layout::Rect::new(2, 3, 12, 4);
        {
            let mut parser = session.parser.lock();
            parser.screen_mut().set_size(4, 32);
            parser.process(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[2;1H12345678901234567890123456789012\x1b[3;1H");
            parser.process("│ left file     │ right file\x1b[3;4H".as_bytes());
            session.fit_screen(&mut parser, body);
        }
        assert!(session.pan_key(KeyEvent::new(
            KeyCode::Right,
            KeyModifiers::ALT | KeyModifiers::SHIFT
        )));
        {
            let mut parser = session.parser.lock();
            session.fit_screen(&mut parser, body);
            assert_eq!(session.view_position(1, 1), Some(Position::new(9, 1)));
            // The dashboard has a different size and must never replace the
            // coordinate map for the next press in the actual pane.
            session.with_preview(&parser, ratatui::layout::Rect::new(0, 0, 6, 2), |s| {
                assert_eq!(s.size(), (2, 6))
            });
        }
        session
            .mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 3,
                    row: 4,
                    modifiers: KeyModifiers::NONE,
                },
                1,
                1,
            )
            .unwrap();
        assert!(matches!(bytes.try_recv(), Ok(Input::Bytes(b)) if b == b"\x1b[<0;10;2M"));
        assert!(session.paste("x").unwrap());
        let mut parser = session.parser.lock();
        session.fit_screen(&mut parser, body);
        assert_eq!(session.view_position(1, 1), Some(Position::new(1, 1)));
    }

    #[test]
    fn linked_wheel_reads_the_whole_fitted_pane_then_scrolls_the_app_through_padding() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program("/bin/sleep", &["30"], tx);
        session.kind = "remote".into();
        let (input, bytes) = std::sync::mpsc::sync_channel(8);
        session.input = input;
        let body = ratatui::layout::Rect::new(0, 0, 80, 12);
        {
            let mut parser = session.parser.lock();
            parser.screen_mut().set_size(24, 88);
            parser.process(b"\x1b[?1049h\x1b[?1003h\x1b[?1006h");
            for y in 1..=24 {
                parser.process(format!("\x1b[{y};65H\x1b[44m\x1b[K\x1b[0m").as_bytes());
                if y <= 20 {
                    parser.process(format!("\x1b[{y};2Hmessage row {y:02}").as_bytes());
                }
            }
            parser.process("\x1b[1;66H\x1b[44mSidebar\x1b[0m\x1b[21;2H┃\x1b[22;2H┃ Prompt\x1b[23;2H┃\x1b[24;2HStatus\x1b[22;10H".as_bytes());
        }
        let draw = || {
            let mut parser = session.parser.lock();
            session.fit_screen(&mut parser, body);
            session.with_view_screen(parser.screen(), |s| {
                s.rows(0, body.width).collect::<Vec<_>>()
            })
        };
        let wheel = |kind, column, row| {
            session
                .mouse(
                    MouseEvent {
                        kind,
                        column,
                        row,
                        modifiers: KeyModifiers::NONE,
                    },
                    column,
                    row,
                )
                .unwrap()
        };
        let live = draw();
        assert!(live[0].contains("message row 13") && live[0].contains("Sidebar"));
        assert!(live[9].contains("Prompt") && live[11].contains("Status"));
        assert_eq!(session.view_position(50, 3), None);
        for _ in 0..4 {
            wheel(MouseEventKind::ScrollUp, 50, 3);
            draw();
        }
        let top = draw();
        assert!(top[0].contains("message row 01") && top[0].contains("Sidebar"));
        assert_eq!(&top[8..], &live[8..]);
        assert!(bytes.try_recv().is_err());
        wheel(MouseEventKind::ScrollUp, 50, 3);
        let Ok(Input::Bytes(report)) = bytes.try_recv() else {
            panic!("wheel did not reach the app");
        };
        assert!(report.starts_with(b"\x1b[<64;") && report.ends_with(b";4M"));
        session.parser.lock().process(b"\x1b[1;2Hearlier message");
        assert!(draw()[0].contains("earlier message"));
        for _ in 0..4 {
            wheel(MouseEventKind::ScrollDown, 50, 3);
            draw();
        }
        assert_eq!(draw(), live);
        wheel(MouseEventKind::ScrollDown, 50, 3);
        assert!(
            matches!(bytes.try_recv(), Ok(Input::Bytes(report)) if report.starts_with(b"\x1b[<65;"))
        );
    }

    #[test]
    fn frozen_fitted_history_follows_snapshot_layout_and_thaw() {
        use ratatui::layout::Rect;
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program("/bin/sleep", &["30"], tx);
        session.kind = "remote".into();
        let (input, _bytes) = std::sync::mpsc::sync_channel(2);
        session.input = input;
        let body = Rect::new(0, 0, 18, 4);
        let original = {
            let mut parser = session.parser.lock();
            parser.screen_mut().set_size(8, 55);
            for i in 0..75 {
                parser.process(
                    format!("• Earlier row {i:02} has words that wrap at a narrow width.\r\n")
                        .as_bytes(),
                );
            }
            parser.screen().clone()
        };
        let draw = |source: &vt100::Screen, body: Rect, offset| {
            let mut parser = session.parser.lock();
            session.fit_screen(&mut parser, body);
            let expected = view::FittedView::new(
                source,
                body.height,
                body.width,
                offset,
                None,
                session.codex_layout(&parser, || view::recognizable_codex(source)),
            )
            .unwrap();
            let fitted = session.fitted.borrow();
            let actual = fitted.as_ref().unwrap();
            assert!(actual.matches(body.height, body.width, offset, None));
            assert_eq!(actual.native_offset, expected.native_offset);
            assert_eq!(
                session.scroll_range(parser.screen()),
                (expected.offset, expected.max_offset)
            );
            let shown = actual.screen.state_formatted();
            assert_eq!(shown, expected.screen.state_formatted());
            shown
        };
        draw(&original, body, None);
        session.scroll_to(2);
        draw(&original, body, Some(2));
        assert_eq!(session.view_position(0, 0), None);
        let updated = {
            let mut parser = session.parser.lock();
            for i in 0..20 {
                parser.process(
                    format!("• New message {i:02} with different contents and wrapping.\r\n")
                        .as_bytes(),
                );
            }
            parser.screen().clone()
        };
        session.scroll_to(3);
        let plain = draw(&original, body, Some(3));
        // A linked host can identify the Codex layout after reading started.
        session.parser.lock().callbacks_mut().codex_layout = true;
        assert_ne!(draw(&original, body, Some(3)), plain);
        let resized = Rect::new(0, 0, 21, 5);
        draw(&original, resized, Some(3));

        // A key or paste and a wheel event can arrive before the next paint.
        assert!(session.paste("x").unwrap());
        assert!(
            session
                .fitted
                .borrow()
                .as_ref()
                .unwrap()
                .source(2, 3)
                .is_some()
        );
        assert_eq!(session.view_position(2, 3), None);
        session.scroll_to(3);
        draw(&updated, resized, Some(3));
        let resized_source = {
            let mut parser = session.parser.lock();
            parser.screen_mut().set_size(7, 48);
            parser.process(b"\r\nhost resized\r\n");
            parser.screen().clone()
        };
        draw(&resized_source, resized, Some(3));
        session.scroll_to(0);
        draw(&resized_source, resized, Some(0));
        assert!(session.paste("x").unwrap());
        draw(&resized_source, resized, None);
    }

    #[test]
    fn a_fitted_alternate_screen_scrolls_rewrapped_rows_and_holds_them_while_reading() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let session = spawn_program("/bin/sleep", &["30"], tx);
        let body = ratatui::layout::Rect::new(0, 0, 10, 3);
        let draw = || {
            let mut parser = session.parser.lock();
            session.fit_screen(&mut parser, body);
            session.with_view_screen(parser.screen(), vt100::Screen::contents)
        };
        {
            let mut parser = session.parser.lock();
            parser.screen_mut().set_size(8, 20);
            parser.process(b"\x1b[?1049h\x1b[?25l\x1b[?1000h");
            for y in 1..=8 {
                parser.process(format!("\x1b[{y};1Hline-{y} abcdefghijkl").as_bytes());
            }
            assert_eq!(parser.screen().history_rows(), 0);
        }
        assert!(draw().contains("line-8 abcdefghijkl"));
        let up = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::SHIFT,
        };
        session.mouse(up, 0, 0).unwrap();
        session.mouse(up, 0, 0).unwrap();
        let reading = draw();
        assert!(reading.contains("line-5 abcdefghijkl"), "{reading}");
        assert_eq!(session.view_position(1, 1), None);
        assert_eq!(session.scroll_range(session.parser.lock().screen()).0, 6);
        session.parser.lock().process(b"\x1b[H\x1b[2Jnew output");
        assert_eq!(draw(), reading);
        assert!(session.paste("x").unwrap());
        assert!(draw().contains("new output"));
        // A preview or frozen selection can acknowledge the UI wake while the pane is hidden.
        session.parser.lock().process(b"\x1b[H\x1b[2Jnext output");
        session.dirty.store(false, Ordering::Release);
        assert!(draw().contains("next output"));
    }

    #[test]
    fn mouse_tracking_modes_filter_releases_and_motion() {
        for (mode, expected) in [
            (9, "\x1b[<0;11;21M"),
            (1000, "\x1b[<4;11;21M\x1b[<4;11;21m\x1b[<68;11;21M"),
            (
                1002,
                "\x1b[<4;11;21M\x1b[<4;11;21m\x1b[<36;11;21M\x1b[<68;11;21M",
            ),
            (
                1003,
                "\x1b[<4;11;21M\x1b[<4;11;21m\x1b[<36;11;21M\x1b[<39;11;21M\x1b[<68;11;21M",
            ),
        ] {
            let (mut parser, _) = response_parser();
            parser.process(format!("\x1b[?{mode}h\x1b[?1006h").as_bytes());
            let mut bytes = Vec::new();
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
                MouseEventKind::Drag(MouseButton::Left),
                MouseEventKind::Moved,
                MouseEventKind::ScrollUp,
            ] {
                write_mouse(
                    &mut bytes,
                    MouseEvent {
                        kind,
                        column: 10,
                        row: 20,
                        modifiers: KeyModifiers::SHIFT,
                    },
                    10,
                    20,
                    parser.screen().mouse_protocol_mode(),
                    parser.screen().mouse_protocol_encoding(),
                )
                .unwrap();
            }
            assert_eq!(bytes, expected.as_bytes(), "tracking mode {mode}");
        }
    }

    #[test]
    fn utf8_mouse_coordinates_and_legacy_release_modifiers_are_preserved() {
        let (mut parser, _) = response_parser();
        parser.process(b"\x1b[?1000h\x1b[?1005h");
        let event = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 300,
            row: 120,
            modifiers: KeyModifiers::CONTROL,
        };
        let mut bytes = Vec::new();
        write_mouse(
            &mut bytes,
            event,
            300,
            120,
            parser.screen().mouse_protocol_mode(),
            parser.screen().mouse_protocol_encoding(),
        )
        .unwrap();
        assert_eq!(bytes, "\x1b[M3\u{14d}\u{99}".as_bytes());
        parser.process(b"\x1b[?1005l");
        bytes.clear();
        write_mouse(
            &mut bytes,
            event,
            10,
            20,
            parser.screen().mouse_protocol_mode(),
            parser.screen().mouse_protocol_encoding(),
        )
        .unwrap();
        assert_eq!(bytes, b"\x1b[M3+5");
    }

    #[test]
    fn horizontal_wheel_events_reach_mouse_applications() {
        let mut bytes = Vec::new();
        for kind in [MouseEventKind::ScrollLeft, MouseEventKind::ScrollRight] {
            write_mouse(
                &mut bytes,
                MouseEvent {
                    kind,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                },
                0,
                0,
                vt100::MouseProtocolMode::PressRelease,
                vt100::MouseProtocolEncoding::Sgr,
            )
            .unwrap();
        }
        assert_eq!(bytes, b"\x1b[<66;1;1M\x1b[<67;1;1M");
    }

    #[test]
    fn paste_returns_scrollback_to_live_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let (tx, _rx) = std::sync::mpsc::sync_channel(32);
        let session = Session::spawn(
            1,
            "shell",
            None,
            directory.path(),
            &directory.path().join("unused.sock"),
            tx,
            3,
            20,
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
            parser.process(b"one\r\ntwo\r\nthree\r\nfour\r\n");
            parser.screen_mut().set_scrollback(2);
            assert!(parser.screen().scrollback() > 0);
        }
        session.paste("pasted text").unwrap();
        assert_eq!(session.parser.lock().screen().scrollback(), 0);
    }

    #[test]
    fn replies_never_block_the_reader() {
        let (input, queue) = std::sync::mpsc::sync_channel(1);
        input.send(Input::Bytes(b"pending".to_vec())).unwrap();
        let mut parser = Parser::new_with_callbacks(24, 80, 32, Responses::new(input));
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            parser.process(b"\x1b[6n\x1b[?2026h\x1b]11;?\x07\x1b]10;?\x07");
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(5))
            .expect("parsing waited on a full reply queue");
        assert!(matches!(queue.try_recv(), Ok(Input::Bytes(bytes)) if bytes == b"pending"));
        assert!(queue.try_recv().is_err());
    }

    #[test]
    fn osc_colour_queries_are_queued_for_the_writer_thread() {
        let (mut parser, queue) = response_parser();
        parser.process(b"\x1b]11;?\x07\x1b]10;?\x07\x1b]10;?;?\x07");
        assert!(matches!(
            queue.try_recv(),
            Ok(Input::DefaultColor(ColorQuery::Background))
        ));
        assert!(matches!(
            queue.try_recv(),
            Ok(Input::DefaultColor(ColorQuery::Foreground))
        ));
        assert!(matches!(
            queue.try_recv(),
            Ok(Input::DefaultColor(ColorQuery::Both))
        ));
        assert!(queue.try_recv().is_err());
    }

    #[test]
    fn linked_grid_controls_viewer_wrapping_but_not_the_local_terminal() {
        let (mut parser, _) = response_parser();
        let local = parser.screen().size();
        parser.process(b"\x1b]7502;grid;3;6\x07");
        assert_eq!(parser.screen().size(), local);
        parser.callbacks_mut().muted = true;
        parser.process(b"\x1b]7502;grid;3;");
        parser.process(b"6\x07abcdefg");
        assert_eq!(parser.screen().cursor_position(), (1, 1));
        assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "g");
        parser.process(b"\x1b]7502;grid;0;1\x07\x1b]7502;grid;3;65535\x07");
        assert_eq!(parser.screen().size(), (3, 6));
    }

    #[test]
    fn a_close_token_belongs_to_one_live_attachment_and_can_only_be_used_once() {
        use crate::link::stream::{DATA, read_frame};
        let (tx, events) = std::sync::mpsc::sync_channel(32);
        let mut session = spawn_program("/bin/sleep", &["30"], tx.clone());
        let owner = "1".repeat(32).parse().unwrap();
        let other = "2".repeat(32).parse().unwrap();
        let timeout = Duration::from_secs(5);
        let attach = |session: &mut Session| {
            let (socket, client) = UnixStream::pair().unwrap();
            client.set_read_timeout(Some(timeout)).unwrap();
            session
                .mirror(&owner, (24, 80), socket, tx.clone(), None)
                .unwrap();
            let mut bytes = Vec::new();
            assert_eq!(read_frame(&client, &mut bytes).unwrap(), Some(DATA));
            let (mut screen, _) = response_parser();
            screen.callbacks_mut().muted = true;
            screen.process(&bytes);
            let token = screen.callbacks().close_token.clone().unwrap();
            // Once attached, ordinary agent output cannot replace the host's token.
            screen
                .process(format!("\x1b]7502;view;{}\x07", RequestId::random().unwrap()).as_bytes());
            assert_eq!(screen.callbacks().close_token.as_ref(), Some(&token));
            (token, client)
        };
        let (old, first) = attach(&mut session);
        drop(first);
        while !matches!(events.recv_timeout(timeout).unwrap(), Event::ViewClosed(_)) {}
        let (current, _second) = attach(&mut session);
        assert_ne!(old, current);
        assert!(session.take_closing_view(&owner, &old).is_none());
        assert!(session.take_closing_view(&other, &current).is_none());
        let _closing = session.take_closing_view(&owner, &current).unwrap();
        assert!(session.take_closing_view(&owner, &current).is_none());
    }

    #[test]
    fn child_osc_52_copy_is_held_for_the_reader_loop() {
        let (mut parser, _) = response_parser();
        parser.process(b"\x1b]52;c;Zm9v\x07");
        assert_eq!(
            parser.callbacks().clipboard,
            Some((b"c".to_vec(), b"Zm9v".to_vec()))
        );
    }

    #[test]
    fn linked_output_does_not_copy_to_the_viewer_clipboard() {
        let (mut parser, _) = response_parser();
        parser.callbacks_mut().muted = true;
        parser.process(b"\x1b]52;c;Zm9v\x07");
        assert!(parser.callbacks().clipboard.is_none());
    }

    #[test]
    fn child_osc_52_copy_reaches_the_ui_thread_as_an_event() {
        let (tx, events) = std::sync::mpsc::sync_channel(32);
        let _session = spawn_program("/bin/sh", &["-c", "printf '\\033]52;c;Zm9v\\007'"], tx);
        loop {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(Event::Clipboard { ty, data }) => {
                    assert_eq!((ty, data), (b"c".to_vec(), b"Zm9v".to_vec()));
                    break;
                }
                Ok(_) => {}
                Err(_) => panic!("the OSC 52 copy was not forwarded as an event"),
            }
        }
    }

    #[test]
    fn held_frame_wakes_on_sync_end_and_first_output_after_resize() {
        let (tx, events) = std::sync::mpsc::sync_channel(16);
        let mut session = spawn_program(
            "/bin/sh",
            &[
                "-c",
                r"stty -echo; printf ready; read first; printf '\033[?2026l'; read second; printf resized; exec sleep 30",
            ],
            tx,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.has_output() {
            assert!(Instant::now() < deadline, "the child never became ready");
            std::thread::sleep(Duration::from_millis(5));
        }
        // No frame clears the dirty flag between the two writes of the synchronized update.
        session.parser.lock().process(b"\x1b[?2026h");
        assert!(session.dirty.load(Ordering::Acquire));
        assert!(!session.frame_hold(false).is_zero());
        session.send(b"\n".to_vec()).unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(Event::Dirty(1))
        ));
        assert!(session.frame_hold(false).is_zero());

        session.resize(12, 40).unwrap();
        session.send(b"\n".to_vec()).unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(Event::Dirty(1))
        ));
        assert!(
            session
                .parser
                .lock()
                .screen()
                .contents()
                .contains("resized")
        );
    }

    #[test]
    fn output_wakes_the_ui_even_when_its_queue_was_full() {
        // The queue's one slot is taken before the child writes, so the wake-up for its output
        // finds the queue full.
        let (tx, events) = std::sync::mpsc::sync_channel(1);
        tx.send(Event::Shutdown).unwrap();
        let session = spawn_program(
            "/bin/sh",
            &["-c", "sleep 0.2; printf painted; exec sleep 30"],
            tx,
        );
        // As a frame does, so that the next output wakes the UI.
        session.dirty.store(false, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.has_output() {
            assert!(
                Instant::now() < deadline,
                "the child's output never reached the parser"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Once the UI catches up with its queue, it still hears of the output.
        assert!(matches!(events.recv(), Ok(Event::Shutdown)));
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(Event::Dirty(1))
        ));
    }

    #[test]
    fn paste_strips_escape_bytes_and_brackets_once() {
        assert_eq!(
            paste_bytes("a\x1b[201~b\u{1f980}\x1b", true),
            "\x1b[200~a[201~b\u{1f980}\x1b[201~".as_bytes()
        );
        assert_eq!(paste_bytes("plain\x1b", false), b"plain");
    }

    #[test]
    fn paste_into_non_reading_child_returns_promptly() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let session = spawn_program("/bin/sleep", &["5"], tx);
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Far more than a PTY buffers, so the writer thread stalls on the first chunk.
            let text = "line of pasted text\n".repeat(10_000);
            let mut slowest = Duration::ZERO;
            for _ in 0..2 {
                let started = Instant::now();
                let _ = session.paste(&text);
                slowest = slowest.max(started.elapsed());
            }
            // Once the queue is full, input is refused instead of blocking.
            let refused = (0..INPUT_QUEUE + 2).find_map(|_| session.paste("x").err());
            let _ = done.send((session, slowest, refused.map(|error| error.to_string())));
        });
        let (_session, slowest, refused) = finished
            .recv_timeout(Duration::from_secs(5))
            .expect("paste waited on a child that is not reading");
        assert!(slowest < Duration::from_millis(500), "{slowest:?}");
        let refused = refused.expect("a full queue must refuse input");
        assert!(refused.contains("not reading input"), "{refused}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exit_is_reported_while_background_job_holds_pty() {
        let (tx, events) = std::sync::mpsc::sync_channel(32);
        let session = spawn_program("/bin/sh", &["-c", "set -m; sleep 3 & exit 0"], tx);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Event::Exited { session: 1, .. }) => break,
                Ok(_) => {}
                Err(_) => panic!("the exit was not reported while a background job held the PTY"),
            }
        }
        assert!(!session.alive.load(Ordering::Acquire));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn drop_kills_children_that_ignore_sighup() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let session = spawn_program(
            "/bin/sh",
            &["-c", "trap '' HUP; echo ready; while :; do sleep 1; done"],
            tx,
        );
        // Dropping before the trap exists would let the first SIGHUP kill the shell.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.parser.lock().screen().contents().contains("ready") {
            assert!(
                Instant::now() < deadline,
                "the child never installed its trap"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let proc = format!("/proc/{}", session.pid.unwrap());
        assert!(Path::new(&proc).exists());
        drop(session);
        // Crit joins the reapers just before it exits, so by then the child must be killed,
        // or be a zombie that the waiter thread has yet to collect.
        join_reapers();
        let state = || -> Option<char> {
            let stat = std::fs::read_to_string(format!("{proc}/stat")).ok()?;
            stat.rsplit_once(") ")?.1.chars().next()
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        while !matches!(state(), None | Some('Z')) {
            assert!(
                Instant::now() < deadline,
                "the child survived the escalation: state {:?}",
                state()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn spawn_floors_degenerate_sizes() {
        let (tx, _events) = std::sync::mpsc::sync_channel(32);
        let mut session = Session::spawn(
            1,
            "shell",
            None,
            Path::new("/"),
            Path::new("/unused.sock"),
            tx,
            1,
            1,
            Some(("/bin/sleep".into(), vec!["5".into()])),
            false,
            None,
        )
        .unwrap();
        // vt100 panics on 1-row and 1-column grids, which would kill the reader thread.
        assert_eq!(session.parser.lock().screen().size(), (2, 2));
        session.resize(10, 20).unwrap();
        assert_eq!(session.parser.lock().screen().size(), (10, 20));
        session.resize(0, 1).unwrap();
        assert_eq!(session.parser.lock().screen().size(), (2, 2));
    }

    /// The scheduling class of thread `tid`, or of the calling thread for 0, without the flag
    /// that resets it in children; `None` for a thread that is gone.
    #[cfg(target_os = "linux")]
    fn class(tid: libc::pid_t) -> Option<libc::c_int> {
        let policy = scheduling::scheduler_policy(tid);
        (policy >= 0).then_some(policy & !libc::SCHED_RESET_ON_FORK)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn agent_priority_is_inherited_without_a_new_cgroup_or_cpu_affinity() {
        // On a thread of its own in the normal class with the default timer slack, which it
        // hands down to the panes it starts.
        std::thread::spawn(|| {
            // The tests may run in the batch class, which any thread may leave.
            let policy = scheduling::scheduler_policy(0);
            if class(0) == Some(libc::SCHED_BATCH) {
                let normal = libc::SCHED_OTHER | (policy & libc::SCHED_RESET_ON_FORK);
                scheduling::set_scheduler_policy(normal);
            }
            let (slack, unused): (libc::c_ulong, libc::c_ulong) = (50_000, 0);
            unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, slack, unused, unused, unused) };
            if class(0) != Some(libc::SCHED_OTHER) {
                eprintln!("skipped: this thread cannot take the normal scheduling class");
                return;
            }
            let inherited_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
            if inherited_nice < 10 {
                assert_eq!(unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) }, 0);
            }
            let (tx, _events) = std::sync::mpsc::sync_channel(32);
            let script =
                "read slack < /proc/self/timerslack_ns; echo \"pid $$ slack $slack\"; exec sleep 30";
            let spawn = |kind: &str, background: bool| {
                Session::spawn(
                    1,
                    kind,
                    None,
                    Path::new("/"),
                    Path::new("/unused.sock"),
                    tx.clone(),
                    24,
                    80,
                    Some(("/bin/sh".into(), vec!["-c".into(), script.into()])),
                    background,
                    None,
                )
                .unwrap()
            };
            let agent = spawn("omp", true);
            let codex = spawn("codex", true);
            let shell = spawn("shell", true);
            let normal = spawn("opencode", false);
            // The caller keeps its scheduling policy.
            assert_eq!(class(0), Some(libc::SCHED_OTHER));
            let caller_status = std::fs::read_to_string("/proc/thread-self/status").unwrap();
            let caller_cgroup = std::fs::read_to_string("/proc/thread-self/cgroup").unwrap();
            let caller_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
            fn affinity(status: &str) -> &str {
                status.lines().find(|line| line.starts_with("Cpus_allowed_list:")).unwrap()
            }
            for (session, expected, slack) in [
                (&agent, libc::SCHED_BATCH, "slack 1000000"),
                (&codex, libc::SCHED_BATCH, "slack 1000000"),
                (&shell, libc::SCHED_OTHER, "slack 50000"),
                (&normal, libc::SCHED_OTHER, "slack 50000"),
            ] {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !session.parser.lock().screen().contents().contains("slack ") {
                    assert!(
                        Instant::now() < deadline,
                        "{} reported no slack",
                        session.kind
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                let contents = session.parser.lock().screen().contents();
                assert!(contents.contains(slack), "{}: {contents:?}", session.kind);
                let pid: libc::pid_t =
                    contents.split_whitespace().nth(1).unwrap().parse().unwrap();
                assert_eq!(class(pid), Some(expected), "{}", session.kind);
                let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
                let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
                assert_eq!(affinity(&status), affinity(&caller_status));
                assert_eq!(cgroup, caller_cgroup);
                let expected_nice = if expected == libc::SCHED_BATCH {
                    19 // The caller already had at least ten points of niceness.
                } else {
                    caller_nice
                };
                let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as _) };
                assert_eq!(nice, expected_nice);
            }
        })
        .join()
        .unwrap();
    }
}
