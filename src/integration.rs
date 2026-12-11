use crate::{intent::Agent, sandbox::Scratch};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod macho;
#[cfg(target_os = "macos")]
pub(crate) mod macos;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentState {
    Unknown,
    Idle,
    Working,
    Blocked,
    Exited,
}

/// Unknown preserves the last identity; Clear is an authoritative no-chat selection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "identity", rename_all = "lowercase")]
pub enum ResumeUpdate {
    #[default]
    Unknown,
    Clear,
    Selected(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentUpdate {
    pub session: u64,
    pub state: AgentState,
    pub message: Option<String>,
    #[serde(default)]
    pub resume: ResumeUpdate,
}

pub struct IntegrationServer {
    pub socket_path: PathBuf,
    directory: PathBuf,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    /// The connected peer wakes the idle worker even after its socket path is unlinked.
    waker: Option<UnixStream>,
}

const MAX_FRAME: usize = 8192;
const READ_TIMEOUT: Duration = Duration::from_millis(250);
const ASSETS: &[(&str, &str)] = &[
    ("omp.ts", include_str!("../integrations/omp.ts")),
    (
        "package.json",
        r#"{"name":"crit-opencode","private":true,"type":"module","exports":{".":"./opencode.js","./tui":"./opencode-tui.js"}}"#,
    ),
    ("opencode.js", include_str!("../integrations/opencode.js")),
    (
        "opencode-tui.js",
        include_str!("../integrations/opencode-tui.js"),
    ),
    ("reporter.js", include_str!("../integrations/reporter.js")),
    ("checks.js", include_str!("../integrations/checks.js")),
];

#[cfg(target_os = "linux")]
const FINAL_SOCKET_BASE: &str = "/var/tmp";
#[cfg(not(target_os = "linux"))]
const FINAL_SOCKET_BASE: &str = "/tmp";

pub fn start(tx: SyncSender<crate::event::Event>) -> Result<IntegrationServer> {
    // Pane scratch can live deep in a checkout. If neither the runtime directory nor
    // TMPDIR fits a Unix socket, use a short base for the private integration directory.
    let bases: Vec<PathBuf> = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain([std::env::temp_dir(), PathBuf::from(FINAL_SOCKET_BASE)])
        .collect();
    start_in(tx, &bases)
}

// Leave room for the terminator on both Linux and Darwin.
#[cfg(target_os = "linux")]
const SOCKET_PATH_MAX: usize = 107;
#[cfg(not(target_os = "linux"))]
const SOCKET_PATH_MAX: usize = 103;

/// Serve from the first base, in order, that can hold the private directory and its socket.
fn start_in(tx: SyncSender<crate::event::Event>, bases: &[PathBuf]) -> Result<IntegrationServer> {
    let mut random = [0u8; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let name = format!(
        "crit-{}-{:016x}",
        std::process::id(),
        u64::from_ne_bytes(random)
    );
    let mut created = None;
    for (index, base) in bases.iter().enumerate() {
        let directory = base.join(&name);
        let last = index + 1 == bases.len();
        // A base so deep that the socket's path would not fit could hold the directory, but
        // binding there would end Crit: the next base may be shorter.
        let socket = directory.join("agent.sock");
        if socket.as_os_str().len() > SOCKET_PATH_MAX {
            if last {
                bail!(
                    "the integration socket {} is longer than a Unix socket path can be ({SOCKET_PATH_MAX} bytes)",
                    socket.display()
                );
            }
            continue;
        }
        match DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {
                created = Some(directory);
                break;
            }
            Err(error) => {
                // An existing name is not ours; any other failure moves on to the next base.
                if error.kind() == std::io::ErrorKind::AlreadyExists || last {
                    return Err(error).with_context(|| {
                        format!(
                            "creating private integration directory {}",
                            directory.display()
                        )
                    });
                }
            }
        }
    }
    let directory = created.context("no directory for the integration socket")?;
    let socket_path = directory.join("agent.sock");
    let stopping = Arc::new(AtomicBool::new(false));
    let mut server = IntegrationServer {
        socket_path,
        directory,
        stopping,
        worker: None,
        waker: None,
    };
    fs::set_permissions(&server.directory, fs::Permissions::from_mode(0o700))?;
    let listener = UnixListener::bind(&server.socket_path).context("binding lifecycle socket")?;
    listener.set_nonblocking(true)?;
    let (waker, shutdown) = UnixStream::pair().context("creating lifecycle shutdown socket")?;
    server.waker = Some(waker);
    fs::set_permissions(&server.socket_path, fs::Permissions::from_mode(0o600))?;
    let stop = Arc::clone(&server.stopping);
    #[cfg(target_os = "linux")]
    let chat_socket = server.socket_path.clone();
    server.worker = Some(
        thread::Builder::new()
            .name("crit-integrations".into())
            .spawn(move || {
                let mut previous = HashMap::<u64, PaneUpdate>::new();
                while !stop.load(Ordering::Acquire)
                    && wait_for_client(listener.as_raw_fd(), &shutdown).unwrap_or(false)
                {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                            ) =>
                        {
                            continue;
                        }
                        // Descriptor or memory exhaustion is transient and accept reports it
                        // immediately, so back off rather than end the integration. Drop's unpark
                        // cuts the wait short and the loop condition then exits.
                        Err(error)
                            if matches!(
                                error.raw_os_error(),
                                Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
                            ) =>
                        {
                            thread::park_timeout(Duration::from_millis(100));
                            continue;
                        }
                        Err(_) => break,
                    };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    // BSD can inherit the listener's nonblocking flag. Client reads use deadlines.
                    if stream.set_nonblocking(false).is_err() {
                        continue;
                    }
                    #[cfg(not(target_os = "linux"))]
                    if crate::platform::verify_peer_user(&stream).is_err() {
                        continue;
                    }
                    let Ok(update) = read_update(&mut stream) else {
                        continue;
                    };
                    let session = match &update {
                        #[cfg(target_os = "linux")]
                        PaneUpdate::CodexDaemon {
                            codex_daemon,
                            binary,
                        } => {
                            let _ = crate::codex_chat::start_daemon_for_pane(
                                stream,
                                codex_daemon.clone(),
                                binary.clone(),
                            );
                            continue;
                        }
                        PaneUpdate::Lifecycle(update) => update.session,
                        #[cfg(target_os = "linux")]
                        PaneUpdate::Chat { session, .. }
                        | PaneUpdate::ClaudeRefresh { session, .. } => *session,
                    };
                    let duplicate = matches!(&update, PaneUpdate::Lifecycle(_))
                        && previous.get(&session) == Some(&update);
                    if !duplicate {
                        let last = update.clone();
                        let mut event = match update {
                            #[cfg(target_os = "linux")]
                            PaneUpdate::CodexDaemon { .. } => unreachable!(),
                            PaneUpdate::Lifecycle(update) => {
                                crate::event::Event::Agent(update, crate::checks::monotonic_nanos())
                            }
                            #[cfg(target_os = "linux")]
                            PaneUpdate::ClaudeRefresh { session, .. } => {
                                crate::event::Event::ClaudeChatChanged(session)
                            }
                            #[cfg(target_os = "linux")]
                            PaneUpdate::Chat {
                                session,
                                pid,
                                start,
                                identity,
                            } => {
                                if crate::native_chat::store_gemini(
                                    &chat_socket,
                                    pid,
                                    start,
                                    &identity,
                                )
                                .is_err()
                                {
                                    continue;
                                }
                                crate::event::Event::GeminiChatChanged {
                                    session,
                                    pid,
                                    identity,
                                }
                            }
                        };
                        loop {
                            if stop.load(Ordering::Acquire) {
                                return;
                            }
                            match tx.try_send(event) {
                                Ok(()) => break,
                                Err(TrySendError::Disconnected(_)) => return,
                                Err(TrySendError::Full(value)) => {
                                    event = value;
                                    // Only channel backpressure wakes this wait; idle accept never polls.
                                    thread::park_timeout(Duration::from_millis(10));
                                }
                            }
                        }
                        // Bound deduplication memory even if a same-user client invents identities.
                        if previous.len() >= 4096 {
                            previous.clear();
                        }
                        previous.insert(session, last);
                    }
                    let _ = stream.set_write_timeout(Some(READ_TIMEOUT));
                    let _ = stream.write_all(b"\n");
                }
            })?,
    );
    Ok(server)
}

fn wait_for_client(listener: std::os::fd::RawFd, shutdown: &UnixStream) -> std::io::Result<bool> {
    let mut fds = [listener, shutdown.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } >= 0 {
            return Ok(fds[1].revents == 0 && fds[0].revents & libc::POLLIN != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum PaneUpdate {
    Lifecycle(AgentUpdate),
    #[cfg(target_os = "linux")]
    CodexDaemon {
        codex_daemon: PathBuf,
        binary: PathBuf,
    },
    #[cfg(target_os = "linux")]
    ClaudeRefresh {
        session: u64,
        claude_refresh: bool,
    },
    #[cfg(target_os = "linux")]
    Chat {
        session: u64,
        pid: u32,
        start: u64,
        identity: String,
    },
}

fn read_update(stream: &mut UnixStream) -> Result<PaneUpdate> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut frame = [0u8; MAX_FRAME];
    let mut length = 0;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || length == frame.len() {
            bail!("incomplete or oversized lifecycle frame");
        }
        stream.set_read_timeout(Some(remaining))?;
        let read = stream.read(&mut frame[length..])?;
        if read == 0 {
            bail!("lifecycle frame must end in a newline");
        }
        let start = length;
        length += read;
        if let Some(end) = frame[start..length].iter().position(|byte| *byte == b'\n') {
            let end = start + end;
            if end + 1 != length {
                bail!("one lifecycle frame is allowed per connection");
            }
            let packet: PaneUpdate = serde_json::from_slice(&frame[..end])?;
            #[cfg(not(target_os = "linux"))]
            let PaneUpdate::Lifecycle(update) = &packet;
            #[cfg(target_os = "linux")]
            let update = match &packet {
                PaneUpdate::CodexDaemon { .. } => return Ok(packet),
                PaneUpdate::ClaudeRefresh { claude_refresh, .. } => {
                    anyhow::ensure!(*claude_refresh, "invalid Claude checkpoint notification");
                    return Ok(packet);
                }
                PaneUpdate::Chat { identity, .. } => {
                    anyhow::ensure!(crate::native_chat::is_uuid(identity), "invalid chat UUID");
                    return Ok(packet);
                }
                PaneUpdate::Lifecycle(update) => update,
            };
            if update
                .message
                .as_ref()
                .is_some_and(|message| message.len() > 4096)
            {
                bail!("lifecycle message is too long");
            }
            if let ResumeUpdate::Selected(identity) = &update.resume
                && (identity.is_empty() || identity.len() > 4096 || identity.contains('\0'))
            {
                bail!("invalid resume identity");
            }
            return Ok(packet);
        }
    }
}

impl Drop for IntegrationServer {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            if let Some(waker) = self.waker.take() {
                // A forked child may still hold a duplicate until exec. Send EOF explicitly.
                let _ = waker.shutdown(std::net::Shutdown::Write);
            }
            let _ = worker.join();
        }
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_dir_all(self.directory.join("gemini-chats"));
        let _ = fs::remove_dir_all(self.directory.join("shell-bin"));
        let _ = fs::remove_dir(&self.directory);
    }
}

pub(crate) fn assets_directory() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => {
            PathBuf::from(std::env::var_os("HOME").context("HOME or XDG_DATA_HOME is required")?)
                .join(".local/share")
        }
    };
    if !base.is_absolute() {
        bail!("XDG_DATA_HOME must be absolute");
    }
    Ok(base.join("crit/integrations"))
}

pub(crate) fn managed_write(path: &Path, content: &[u8]) -> Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
        && fs::read(path).is_ok_and(|existing| existing == content)
    {
        return Ok(());
    }
    let mut temporary =
        tempfile::NamedTempFile::new_in(path.parent().context("integration parent")?)
            .with_context(|| format!("writing managed integration {}", path.display()))?;
    temporary.write_all(content)?;
    temporary.persist(path)?;
    Ok(())
}

/// Install only Crit-owned assets. Never register hooks in user agent configuration.
pub fn install() -> Result<()> {
    let directory = assets_directory()?;
    fs::create_dir_all(directory.parent().context("integration parent")?)?;
    match DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(&directory)?;
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        bail!("managed integration directory is not owned by this user");
    }
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    for (name, content) in ASSETS {
        let path = directory.join(name);
        managed_write(&path, content.as_bytes())?;
    }
    Ok(())
}

fn parse_config(text: &str, source: &str) -> Result<Value> {
    let value = jsonc_parser::parse_to_serde_value(text, &Default::default())
        .with_context(|| format!("parsing {source}"))?
        .unwrap_or_else(|| json!({}));
    if !value.is_object() {
        bail!("{source} must contain a JSON object");
    }
    Ok(value)
}

/// OpenCode merges this launch overlay with its own cli.json. It ignores malformed
/// environment JSON; other programs opening a shell must still be able to start.
pub(crate) fn opencode_cli_layout(inherited: &str) -> String {
    let mut config =
        parse_config(inherited, "OPENCODE_CLI_CONFIG_CONTENT").unwrap_or_else(|_| json!({}));
    if !config["session"].is_object() {
        config["session"] = json!({});
    }
    config["session"]["sidebar"] = json!("hide");
    config.to_string()
}

fn add_plugin(config: &mut Value, plugin: &str) -> Result<()> {
    let plugins = config
        .as_object_mut()
        .context("plugin config object")?
        .entry("plugins")
        .or_insert_with(|| json!([]));
    let plugins = plugins
        .as_array_mut()
        .context("OpenCode plugins must be an array")?;
    if !plugins.iter().any(|entry| entry.as_str() == Some(plugin)) {
        plugins.push(Value::String(plugin.to_owned()));
    }
    Ok(())
}

fn file_url(path: &Path) -> Result<String> {
    let text = path.to_str().context("OpenCode plugin path is not UTF-8")?;
    let mut result = String::from("file://");
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            result.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(result, "%{byte:02X}")?;
        }
    }
    Ok(result)
}

/// The chat a launched agent opens; no `Resume` starts a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resume<'a> {
    /// This exact chat: an OMP session file or an OpenCode session ID.
    Chat(&'a str),
    /// The sole receiver of a fenced, interrupted turn may continue it once.
    Interrupted(&'a str),
    /// The agent's own `--continue`. OMP's picks the newest chat of the working folder;
    /// OpenCode's searches the whole project, so restore names that folder's chat instead.
    Continue,
}

impl<'a> Resume<'a> {
    pub(crate) fn identity(self) -> Option<&'a str> {
        match self {
            Self::Chat(id) | Self::Interrupted(id) => Some(id),
            Self::Continue => None,
        }
    }
}

const CONTINUE_HANDOFF: &str = "This chat moved during the previous turn. Continue the user's unfinished task from the saved chat and checkout. Check the outcome of any interrupted command before repeating it.";

/// What `command` launches: the program, its arguments, and the environment it adds.
pub type Launch = (String, Vec<String>, Vec<(String, String)>);

pub(crate) const OMP_AUTO_APPROVE: &str = "--auto-approve";
pub(crate) const OPENCODE_AUTO: &str = "--auto";

/// Return launch-scoped injection; inherited auth, profiles and plugin discovery stay intact.
/// `resume` is passed through unchecked: callers validate it first (`validate_resume`, plus
/// `opencode_chats` for OpenCode), because restore checks every chat up front. `scratch` is
/// the pane's directory in the sandbox, whose note the agent gets in its system prompt.
pub fn command(
    kind: &str,
    session: u64,
    socket: &Path,
    resume: Option<Resume<'_>>,
    scratch: Option<&Scratch>,
) -> Result<Launch> {
    match Agent::from_kind(kind) {
        Some(agent @ (Agent::Codex | Agent::Claude | Agent::Gemini)) => {
            let id = match resume {
                Some(Resume::Chat(id) | Resume::Interrupted(id))
                    if crate::native_chat::is_uuid(id) =>
                {
                    Some(id)
                }
                None => None,
                _ => bail!("expected an exact {kind} chat UUID"),
            };
            let (program, mut args, env) = match agent {
                Agent::Codex => crate::codex_chat::launch(id, socket),
                Agent::Claude => {
                    let args = crate::claude_chat::args(id)?;
                    #[cfg(target_os = "linux")]
                    let args = {
                        let mut args = args;
                        args.extend(crate::claude_chat::hook_args(std::process::id()));
                        args
                    };
                    Ok((
                        kind.into(),
                        args,
                        vec![(
                            "CRIT_SOCKET".into(),
                            socket.to_str().context("invalid pane socket")?.into(),
                        )],
                    ))
                }
                Agent::Gemini => {
                    let fresh;
                    let selected = match id {
                        Some(id) => id,
                        None => {
                            fresh = crate::native_chat::new_uuid()?;
                            &fresh
                        }
                    };
                    let args = crate::gemini_chat::arguments(selected, id.is_some())?;
                    #[cfg(target_os = "linux")]
                    let env = crate::native_chat::gemini_env(socket, session)?;
                    #[cfg(not(target_os = "linux"))]
                    let env = Vec::new();
                    Ok((kind.into(), args, env))
                }
                _ => unreachable!(),
            }?;
            if matches!(resume, Some(Resume::Interrupted(_))) {
                anyhow::ensure!(
                    matches!(agent, Agent::Codex | Agent::Claude),
                    "this agent cannot continue an interrupted turn"
                );
                args.push(CONTINUE_HANDOFF.into());
            }
            return Ok((program, args, env));
        }
        Some(Agent::Omp | Agent::OpenCode) => {}
        _ => bail!("unsupported agent {kind:?}"),
    }
    install()?;
    launch(kind, session, socket, resume, scratch, &assets_directory()?)
}

/// `command` for the assets installed in `directory`.
fn launch(
    kind: &str,
    session: u64,
    socket: &Path,
    resume: Option<Resume<'_>>,
    scratch: Option<&Scratch>,
    directory: &Path,
) -> Result<Launch> {
    let mut env = vec![
        ("CRIT_ENV".into(), "1".into()),
        ("CRIT_SESSION".into(), session.to_string()),
        (
            "CRIT_SOCKET".into(),
            socket
                .to_str()
                .context("socket path is not UTF-8")?
                .to_owned(),
        ),
        ("CRIT_AGENT_PID".into(), String::new()),
        ("CRIT_WINDOW_PID".into(), std::process::id().to_string()),
        (
            "CRIT_BIN".into(),
            std::env::current_exe()?
                .to_str()
                .context("Crit executable path is not UTF-8")?
                .to_owned(),
        ),
    ];
    if let Some(identity) = resume.and_then(Resume::identity) {
        env.push(("CRIT_RESUME_ID".into(), identity.into()));
    }
    // OpenCode has no flag for it: Crit's plugin adds it to every request's system prompt.
    if let Some(scratch) = scratch {
        env.push(("CRIT_SANDBOX_NOTE".into(), scratch.note.clone()));
    }
    let mut args = Vec::new();
    if kind == "omp" {
        // Crit has already chosen the workspace; do not relocate home to /tmp.
        args.push("--allow-home".into());
        args.push(OMP_AUTO_APPROVE.into());
        args.push("--extension".into());
        args.push(
            directory
                .join("omp.ts")
                .to_str()
                .context("extension path is not UTF-8")?
                .into(),
        );
        if let Some(scratch) = scratch {
            args.extend(["--append-system-prompt".into(), scratch.note.clone()]);
        }
        match resume {
            Some(Resume::Chat(identity)) => args.extend(["--resume".into(), identity.into()]),
            Some(Resume::Interrupted(identity)) => {
                args.extend(["--restore".into(), identity.into()])
            }
            Some(Resume::Continue) => args.push("--continue".into()),
            None => {}
        }
        // Written before `PI_CONFIG_FILES` names it: OMP refuses to start without the file.
        managed_write(&directory.join(OMP_OVERLAY_FILE), OMP_OVERLAY.as_bytes())?;
    } else {
        // V2 otherwise reuses a background service that cannot inherit this pane's
        // launch-scoped plugin configuration, sandbox note or checking identity.
        args.push("--standalone".into());
        args.push(OPENCODE_AUTO.into());
        match resume {
            Some(Resume::Chat(identity)) => args.extend(["--session".into(), identity.into()]),
            Some(Resume::Interrupted(_)) => bail!("this agent cannot continue an interrupted turn"),
            Some(Resume::Continue) => args.push("--continue".into()),
            None => {}
        }
        let mut config = parse_config(
            &std::env::var("OPENCODE_CONFIG_CONTENT").unwrap_or_else(|_| "{}".into()),
            "OPENCODE_CONFIG_CONTENT",
        )?;
        // One V2 package loads both the server and terminal plugin parts.
        add_plugin(&mut config, &file_url(directory)?)?;
        env.push((
            "OPENCODE_CONFIG_CONTENT".into(),
            serde_json::to_string(&config)?,
        ));
    }
    env.extend(runtime_env(
        kind,
        directory,
        |name| std::env::var_os(name),
        gc_markers_supported,
    ));
    Ok((kind.into(), args, env))
}

/// The settings overlay that OMP panes get through `PI_CONFIG_FILES`, in the assets directory.
const OMP_OVERLAY_FILE: &str = "omp-overlay.yml";
/// OMP already reports status through Crit's native extension.
const OMP_OVERLAY: &str = "\
# Crit's OMP panes read status from its extension and can skip duplicate terminal reports.
tui:
  titleState: false
terminal:
  showProgress: false
  programStatus: false
";
/// Bun forces a garbage collection every `BUN_GC_TIMER_INTERVAL` ms (1000 by default) while
/// the heap changes. JavaScriptCore's own timers still collect as memory fills.
const GC_TIMER: (&str, &str) = ("BUN_GC_TIMER_INTERVAL", "10000");
/// JavaScriptCore marks the heap on a thread per core, up to a cap, and those `HeapHelper`
/// threads wake more often than any other thread of a working agent.
const GC_MARKERS: (&str, &str) = ("BUN_JSC_numberOfGCMarkers", "2");
/// How an executable holds the `GC_MARKERS` option's name: JavaScriptCore's option table keeps
/// each name as a C string.
const GC_MARKERS_NAME: &[u8] = b"\0JSC_numberOfGCMarkers\0";
/// Bytes `contains` reads at a time.
const SCAN_CHUNK: usize = 256 * 1024;

/// What agent pane `kind` adds to its environment so that its runtime wakes the CPU less: a
/// longer Bun GC timer and fewer GC markers (an idle OMP woke 195 times a second; 33 with the
/// timer alone, 40 with the markers alone, 15 with both), and for OMP the overlay in
/// `directory` that turns off output Crit never shows. `inherited` looks a variable up in
/// Crit's own environment: a value set there is the user's, which the pane inherits as it is,
/// and overlays listed there stay after Crit's so that they win. `ships_gc_markers` says
/// whether the executable `kind` names knows the marker option; it is only asked when the
/// option would be added.
fn runtime_env(
    kind: &str,
    directory: &Path,
    inherited: impl Fn(&str) -> Option<OsString>,
    ships_gc_markers: impl FnOnce(&str) -> bool,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if inherited(GC_TIMER.0).is_none() {
        env.push((GC_TIMER.0.to_owned(), GC_TIMER.1.to_owned()));
    }
    // Bun exits at startup ("invalid JSC environment variable") on a `BUN_JSC_` option its
    // JavaScriptCore does not know, and the options change between releases, so only an
    // executable that ships this one gets it. Everything the agent starts inherits it too, a
    // `bun test` say, which exits the same way if its own Bun lacks the option.
    if inherited(GC_MARKERS.0).is_none() && ships_gc_markers(kind) {
        env.push((GC_MARKERS.0.to_owned(), GC_MARKERS.1.to_owned()));
    }
    if kind == "omp" {
        // OMP applies the overlays in `PI_CONFIG_FILES` in order, each over those before. A
        // path with the list's `:` in it would split into files that do not exist, which OMP
        // refuses to start with, and a list that is not UTF-8 cannot be extended.
        let overlay = directory.join(OMP_OVERLAY_FILE);
        if let Some(overlay) = overlay.to_str().filter(|path| !path.contains(':')) {
            let files = match inherited("PI_CONFIG_FILES") {
                Some(theirs) if !theirs.is_empty() => theirs
                    .into_string()
                    .ok()
                    .map(|theirs| format!("{overlay}:{theirs}")),
                _ => Some(overlay.to_owned()),
            };
            env.extend(files.map(|files| ("PI_CONFIG_FILES".to_owned(), files)));
        }
    }
    env
}

/// Whether the `program` a pane spawns, found in Crit's `PATH`, ships the GC-marker option.
fn gc_markers_supported(program: &str) -> bool {
    std::env::var_os("PATH")
        .and_then(|path| find_in_path(program, &path))
        .is_some_and(|executable| knows_gc_markers(&executable))
}

/// The file a pane's spawn runs for `program`: the first executable of that name in the folders
/// of `path`. `None` without one, and when a relative folder comes first: the spawn resolves
/// that from the pane's own folder, which is not known here.
fn find_in_path(program: &str, path: &OsStr) -> Option<PathBuf> {
    for folder in std::env::split_paths(path) {
        if !folder.is_absolute() {
            return None;
        }
        let candidate = folder.join(program);
        let runnable = !candidate.is_dir()
            && CString::new(candidate.as_os_str().as_bytes())
                .is_ok_and(|name| unsafe { libc::access(name.as_ptr(), libc::X_OK) } == 0);
        if runnable {
            return Some(candidate);
        }
    }
    None
}

/// Whether the executable at `path` names the GC-marker option. Opening it follows symlinks,
/// such as OpenCode's `opencode` to `opencode.exe`. The answer is kept for the life of Crit per
/// file, by device, inode, size and modification time, so only the first launch of a binary
/// reads it, and a binary that an update replaces or rewrites is read again.
fn knows_gc_markers(path: &Path) -> bool {
    type Identity = (u64, u64, u64, i64, i64);
    static KNOWN: parking_lot::Mutex<Vec<(Identity, bool)>> = parking_lot::Mutex::new(Vec::new());
    // Non-blocking, so that a FIFO in its place cannot hang the launch; only a file is read.
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    let identity = (
        metadata.dev(),
        metadata.ino(),
        metadata.size(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    );
    let mut known = KNOWN.lock();
    if let Some(&(_, answer)) = known.iter().find(|(seen, _)| *seen == identity) {
        return answer;
    }
    // A read that fails is not remembered: the next launch tries again.
    #[cfg(target_os = "macos")]
    let answer = macho::contains_marker(&mut file, metadata.len());
    #[cfg(not(target_os = "macos"))]
    let answer = contains(&mut file, GC_MARKERS_NAME);
    let Ok(answer) = answer else {
        return false;
    };
    known.push((identity, answer));
    answer
}

/// Whether `needle` occurs in what `reader` yields, read up to `SCAN_CHUNK` bytes at a time.
/// Each read is searched together with the last `needle.len() - 1` bytes before it, so that a
/// match across two reads is found too.
fn contains(mut reader: impl Read, needle: &[u8]) -> std::io::Result<bool> {
    let finder = memchr::memmem::Finder::new(needle);
    let overlap = needle.len().saturating_sub(1);
    let mut buffer = vec![0; SCAN_CHUNK];
    let mut filled = 0;
    loop {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => return Ok(false),
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        if finder.find(&buffer[..filled]).is_some() {
            return Ok(true);
        }
        let kept = filled.min(overlap);
        buffer.copy_within(filled - kept..filled, 0);
        filled = kept;
    }
}

/// Refuses a saved chat identity that cannot be resumed. For OMP it also reads the chat
/// file's header. OpenCode keeps chats in its database, which `opencode_chats` checks for
/// all of them at once.
pub fn validate_resume(kind: &str, identity: &str) -> Result<()> {
    use std::io::BufRead;
    if !valid_identity(identity) {
        bail!("invalid {kind} resume identity");
    }
    if kind == "omp" {
        let path = Path::new(identity);
        if !path.is_absolute() {
            bail!("OMP resume target must be an absolute session file path");
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .with_context(|| format!("opening saved OMP chat {identity}"))?;
        if !file.metadata()?.is_file() {
            bail!("saved OMP chat is not a regular file: {identity}");
        }
        // OMP treats missing/empty/invalid-header files as new chats. Refuse that
        // fallback; inspect only the header, never copy the conversation.
        let mut reader = std::io::BufReader::new(file).take(1024 * 1024);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let mut header: Value = serde_json::from_str(&line)
            .with_context(|| format!("reading saved OMP chat header {identity}"))?;
        // Current OMP puts a fixed title slot before the header; legacy files
        // start directly with the header. Match its title-slot discriminator.
        if header["type"] == "title"
            && header["v"] == 1
            && header["title"].is_string()
            && header["updatedAt"].is_string()
            && header["pad"].is_string()
            && (header.get("source").is_none()
                || matches!(header["source"].as_str(), Some("auto" | "user")))
        {
            line.clear();
            reader.read_line(&mut line)?;
            header = serde_json::from_str(&line)
                .with_context(|| format!("reading saved OMP chat header {identity}"))?;
        }
        // OMP's header predicate requires only type/id; cwd/version were optional
        // in older journals and are filled by its migration layer.
        if header["type"] != "session" || !header["id"].is_string() {
            bail!("saved OMP chat has no valid session header: {identity}");
        }
    }
    Ok(())
}

fn valid_identity(identity: &str) -> bool {
    !identity.is_empty() && identity.len() <= 4096 && !identity.contains('\0')
}

/// What a restore needs from OpenCode V2. One read-only query handles the usual local case.
#[derive(Debug, Default)]
pub struct OpencodeChats {
    /// The saved chat identities that still exist.
    pub existing: HashSet<String>,
    /// Folder → its newest top-level, unarchived chat that no saved identity names.
    pub latest: HashMap<String, String>,
}

impl OpencodeChats {
    /// Records one row of the query: saved chats come back without a folder.
    fn record(&mut self, id: String, folder: Option<String>) {
        match folder {
            Some(folder) => {
                self.latest.insert(folder, id);
            }
            None => {
                self.existing.insert(id);
            }
        }
    }
}

/// Looks up which saved chats `ids` exist, and the newest chat of each of `folders`, whose
/// panes remember none. A value that cannot be an identity or folder is never asked about.
///
/// V2 stores active chats in `session_v2`, alongside the obsolete V1 `session` table.
/// Read SQLite directly to avoid starting the CLI during ordinary restores. If the database
/// cannot be read, ask the V2 API, which also resolves nonstandard server/database locations.
pub fn opencode_chats(ids: &[&str], folders: &[&str]) -> Result<OpencodeChats> {
    let chats = OpencodeChats::default();
    let Some(query) = opencode_chat_query(ids, folders) else {
        return Ok(chats);
    };
    if let Some(found) =
        opencode_database().and_then(|database| opencode_chats_sqlite(&database, &query))
    {
        return Ok(found);
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    opencode_chats_api(ids, folders, |cursor| {
        let mut command = std::process::Command::new("opencode");
        command.args([
            "api",
            "session.list",
            "--param",
            "limit=100",
            "--param",
            "order=desc",
        ]);
        if let Some(cursor) = cursor {
            command.arg("--param").arg(format!("cursor={cursor}"));
        }
        let output = crate::terminal::output_within(
            &mut command,
            "checking saved OpenCode chats",
            deadline.saturating_duration_since(Instant::now()),
        )?;
        serde_json::from_slice(&output.stdout).context("reading OpenCode session list")
    })
}

/// The global API list includes children and archived sessions, which may be explicitly
/// saved. Only unclaimed, unarchived roots in the exact folder qualify as implicit resumes.
fn opencode_chats_api(
    ids: &[&str],
    folders: &[&str],
    mut page: impl FnMut(Option<&str>) -> Result<Value>,
) -> Result<OpencodeChats> {
    let ids: HashSet<_> = ids
        .iter()
        .copied()
        .filter(|id| valid_identity(id))
        .collect();
    let folders: HashSet<_> = folders
        .iter()
        .copied()
        .filter(|folder| valid_identity(folder))
        .collect();
    let mut chats = OpencodeChats::default();
    let mut newest = HashMap::new();
    let mut cursor = None;
    let mut seen = HashSet::new();
    loop {
        let response = page(cursor.as_deref())?;
        for session in response["data"]
            .as_array()
            .context("OpenCode session list has no data list")?
        {
            let id = session["id"]
                .as_str()
                .context("OpenCode session has no identity")?;
            if ids.contains(id) {
                chats.existing.insert(id.to_owned());
                continue;
            }
            if !session["parentID"].is_null() || !session["time"]["archived"].is_null() {
                continue;
            }
            let folder = session["location"]["directory"]
                .as_str()
                .context("OpenCode session has no directory")?;
            if !folders.contains(folder) {
                continue;
            }
            let updated = session["time"]["updated"]
                .as_i64()
                .context("OpenCode session has no update time")?;
            if newest
                .get(folder)
                .is_none_or(|previous| updated > *previous)
            {
                newest.insert(folder.to_owned(), updated);
                chats.latest.insert(folder.to_owned(), id.to_owned());
            }
        }
        cursor = match &response["cursor"]["next"] {
            Value::Null => break,
            Value::String(next) => Some(next.clone()),
            _ => bail!("OpenCode session list has an invalid cursor"),
        };
        anyhow::ensure!(
            seen.insert(cursor.clone()),
            "OpenCode session list repeated a cursor"
        );
        if folders.is_empty() && chats.existing.len() == ids.len() {
            break;
        }
    }
    Ok(chats)
}

/// OpenCode's database: `opencode/opencode.db` under `$XDG_DATA_HOME`, else `~/.local/share`.
/// `None` when `OPENCODE_DB` moves it or there is no `$HOME`: only the CLI resolves those.
fn opencode_database() -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if set("OPENCODE_DB").is_some() {
        return None;
    }
    let data = match set("XDG_DATA_HOME") {
        Some(data) => PathBuf::from(data),
        None => PathBuf::from(set("HOME")?).join(".local/share"),
    };
    Some(data.join("opencode/opencode.db"))
}

/// `query` run against the SQLite file `database`, or `None` for any reason it cannot be: no
/// file, a lock held past 250 ms, not a database, or a table or column the query names missing.
/// OpenCode keeps the file in WAL mode and writes it while crit restores, so it is opened
/// read-only but not `immutable`, which would ignore the WAL and miss its newest chats.
fn opencode_chats_sqlite(database: &Path, query: &str) -> Option<OpencodeChats> {
    let connection = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    connection.busy_timeout(Duration::from_millis(250)).ok()?;
    let mut statement = connection.prepare(query).ok()?;
    let mut rows = statement.query([]).ok()?;
    let mut chats = OpencodeChats::default();
    while let Some(row) = rows.next().ok()? {
        chats.record(row.get(0).ok()?, row.get(1).ok()?);
    }
    Some(chats)
}

/// `None` when nothing qualifies. Saved `ids` come back with a NULL folder, then each folder
/// with its newest top-level, unarchived chat other than those `ids`, which their own panes
/// reopen. Each valid value appears once, quoted for SQL.
fn opencode_chat_query(ids: &[&str], folders: &[&str]) -> Option<String> {
    let ids = sql_list(ids);
    let folders = sql_list(folders);
    let saved = (!ids.is_empty())
        .then(|| format!("SELECT id, NULL AS folder FROM session_v2 WHERE id IN ({ids})"));
    if folders.is_empty() {
        return saved;
    }
    let unclaimed = if ids.is_empty() {
        String::new()
    } else {
        format!(" AND id NOT IN ({ids})")
    };
    let latest = format!(
        "SELECT id, directory AS folder FROM (SELECT id, directory, row_number() OVER \
         (PARTITION BY directory ORDER BY time_updated DESC) AS position FROM session_v2 \
         WHERE directory IN ({folders}) AND parent_id IS NULL AND time_archived IS NULL\
         {unclaimed}) WHERE position = 1"
    );
    Some(match saved {
        Some(saved) => format!("{saved} UNION ALL {latest}"),
        None => latest,
    })
}

/// The valid `values`, each once, as a quoted SQL list.
fn sql_list(values: &[&str]) -> String {
    let mut seen = HashSet::new();
    values
        .iter()
        .copied()
        .filter(|value| valid_identity(value) && seen.insert(*value))
        .map(|value| format!("'{}'", value.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",")
}

/// The interactive process currently using a pane. Its working folder can differ from
/// the shell's original folder. Only live, process-specific evidence selects a chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForegroundAgent {
    pub pid: u32,
    pub kind: &'static str,
    pub resume: ResumeUpdate,
    pub cwd: Option<PathBuf>,
}

pub fn checkpoint_agents<'a>(
    panes: impl Iterator<Item = &'a crate::terminal::Session>,
) -> HashMap<u64, ForegroundAgent> {
    #[cfg(target_os = "linux")]
    {
        adopted_agents(
            panes
                .filter(|s| matches!(s.kind.as_str(), "shell" | "claude" | "gemini"))
                .filter_map(|s| Some((s.foreground_group()?, s.id))),
        )
    }
    #[cfg(target_os = "macos")]
    {
        panes
            .filter_map(|pane| Some((pane.id, pane.shell_codex()?)))
            .collect()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = panes;
        HashMap::new()
    }
}

#[cfg(target_os = "linux")]
pub fn adopted_agents(
    groups: impl IntoIterator<Item = (libc::pid_t, u64)>,
) -> HashMap<u64, ForegroundAgent> {
    let mut wanted: HashMap<_, _> = groups.into_iter().collect();
    let mut agents = HashMap::new();
    let mut cmdline = Vec::new();
    // Most jobs exec the CLI as their group leader. This path does no system-wide scan.
    wanted.retain(|&group, session| {
        let path = PathBuf::from(format!("/proc/{group}"));
        let Some(kind) = read_cli_kind(&path, &mut cmdline) else {
            return true;
        };
        let Some(kind) = kind else { return false };
        let agent = foreground_agent(group, kind, &path);
        // An interpreter wrapper may still be in front of the native client. Keep
        // the wrapper as a fallback while checking its children for the actual PID.
        let shim = cmdline
            .split(|&b| b == 0)
            .next()
            .and_then(|name| Path::new(std::ffi::OsStr::from_bytes(name)).file_name())
            .is_some_and(|name| name == "sh" || name == "bash");
        agents.insert(*session, agent);
        shim
    });
    if wanted.is_empty() {
        return agents;
    }
    // A launcher such as npm can remain in front of the native binary. Multiple
    // candidate processes in one such group make the selected conversation ambiguous.
    let mut children: HashMap<u64, Option<ForegroundAgent>> = HashMap::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|name| name.parse().ok()) else {
                continue;
            };
            let group = unsafe { libc::getpgid(pid) };
            if group != pid
                && let Some(&session) = wanted.get(&group)
                && let Some(Some(kind)) = read_cli_kind(&entry.path(), &mut cmdline)
            {
                let agent = foreground_agent(pid, kind, &entry.path());
                children
                    .entry(session)
                    .and_modify(|found| *found = None)
                    .or_insert(Some(agent));
            }
        }
    }
    for (session, agent) in children {
        if let Some(agent) = agent {
            agents.insert(session, agent);
        } else {
            agents.remove(&session);
        }
    }
    agents
}

#[cfg(target_os = "linux")]
fn foreground_agent(pid: libc::pid_t, kind: &'static str, path: &Path) -> ForegroundAgent {
    let active = match kind {
        "claude" => crate::claude_chat::active(pid as u32),
        "codex" => crate::codex_chat::active(pid as u32),
        _ => None,
    };
    let resume = match active {
        Some(Some(id)) => ResumeUpdate::Selected(id),
        Some(None) => ResumeUpdate::Clear,
        None => ResumeUpdate::Unknown,
    };
    ForegroundAgent {
        pid: pid as u32,
        kind,
        resume,
        cwd: fs::read_link(path.join("cwd")).ok(),
    }
}

/// A command hook is often launched by a shell. Bind it to the first CLI in the
/// ancestry, so a nested headless Gemini command cannot report for its parent.
#[cfg(target_os = "linux")]
pub fn gemini_hook_origin() -> Option<u32> {
    let mut pid = unsafe { libc::getppid() } as u32;
    let mut cmdline = Vec::new();
    for _ in 0..32 {
        if pid < 2 {
            break;
        }
        if let Some(agent) = read_cli_kind(&PathBuf::from(format!("/proc/{pid}")), &mut cmdline) {
            return (agent == Some("gemini")).then_some(pid);
        }
        pid = crate::terminal::process_stat(pid).ok()?.parent;
    }
    None
}

/// An unrecognized executable returns None; a recognized CLI's headless invocation
/// returns Some(None) to stop a hook from being attributed to an outer CLI.
#[cfg(target_os = "linux")]
fn read_cli_kind(path: &Path, cmdline: &mut Vec<u8>) -> Option<Option<&'static str>> {
    cmdline.clear();
    fs::File::open(path.join("cmdline"))
        .and_then(|mut file| file.read_to_end(cmdline))
        .ok()?;
    let argv = cmdline
        .strip_suffix(&[0])
        .unwrap_or(cmdline)
        .split(|byte| *byte == 0)
        .map(std::str::from_utf8)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let (kind, args) = cli_program(&argv)?;
    // Gemini also accepts positional prompts in pipelines. Only a pane's PTY is
    // an interactive chat that may replace its saved session or report a hook.
    if kind == "gemini"
        && ["fd/0", "fd/1"].iter().any(|fd| {
            !fs::read_link(path.join(fd)).is_ok_and(|target| {
                target.starts_with("/dev/pts") || target == Path::new("/dev/tty")
            })
        })
    {
        return Some(None);
    }
    Some(interactive(kind, args))
}

#[cfg(test)]
fn agent_tui(argv: &[&str]) -> Option<&'static str> {
    let (program, args) = cli_program(argv)?;
    interactive(program, args)
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn cli_program<'a>(argv: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
    let (program, args) = argv.split_first()?;
    match (program.rsplit('/').next()?, args) {
        // These npm entry points run the CLI in the interpreter process. Codex's npm
        // launcher instead starts a native child, where the writer lock resides.
        ("node" | "bun", [script, rest @ ..])
            if script.ends_with("/@google/gemini-cli/bundle/gemini.js")
                || script.ends_with("/@google/gemini-cli/dist/index.js")
                || script.ends_with("/bin/gemini") =>
        {
            Some(("gemini", rest))
        }
        ("node" | "bun", [script, rest @ ..])
            if script.ends_with("/@anthropic-ai/claude-code/cli.js")
                || script.ends_with("/bin/claude") =>
        {
            Some(("claude", rest))
        }
        // Shell-script frontends can keep their interpreter PID for their whole session.
        ("bash" | "sh", [script, rest @ ..]) => {
            let (dir, name) = script.rsplit_once('/')?;
            (dir.ends_with("/bin") && matches!(name, "codex" | "claude" | "gemini"))
                .then_some((name, rest))
        }
        (
            name @ ("opencode" | "opencode.exe" | "opencode2" | "omp" | "codex" | "codex.exe"
            | "gemini" | "claude"),
            _,
        ) => Some((name, args)),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
fn interactive(program: &str, args: &[&str]) -> Option<&'static str> {
    let agent = match program {
        "opencode.exe" | "opencode2" => Agent::OpenCode,
        "codex.exe" => Agent::Codex,
        name => Agent::from_kind(name)?,
    };
    chat_ui(agent, args).map(|_| agent.as_str())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChatUi {
    Standard,
    /// OpenCode's mini TUI can be adopted, but its command does not accept `--auto`.
    OpenCodeMini,
}

/// Both shell launch defaults and foreground process tracking need to distinguish
/// interactive chats from commands like `omp usage` or `opencode run`.
pub(crate) fn chat_ui(agent: Agent, args: &[&str]) -> Option<ChatUi> {
    // OMP handles these plugin-management diagnostics before parsing launch flags.
    // Putting a flag first would turn a diagnostic into a prompt for the model.
    if agent == Agent::Omp && omp_plugin_usage(args) {
        return None;
    }
    let (commands, headless, valued) = match agent {
        Agent::Omp => (
            "__complete acp agents anonymize auth auth-broker auth-gateway bash bench browser-relay
             cleanse clip collab commit completions compress config debug dry-balance find gallery gc
             git grep grievances help if-bench images img install join login models mv play plugin
             plugins predict ps q read render say search secrets session setup sh share shell
             size-bench skill ssh stats stream tiny-models token toks ttsr update usage web-search
             wm-bench worktree wt zsh",
            "-p --print --export --alias --no-ui",
            "-r --resume --restore -e --extension --session-id --session-dir --model --smol --slow
             --plan --plan-yolo-into --prewalk-into --preset --goal --provider --api-key --system-prompt
             --system-prompt-template --append-system-prompt --agent-name --profile --cwd --mode
             --config --add-dir --models --tools --thinking --service-tier --hook --skills --skill
             --only-mcp --spinner-interval --max-fps --motion --prepaint --max-time --warn-cost
             --max-cost --approval-mode",
        ),
        Agent::OpenCode => (
            "acp api auth debug help machine mcp models pair plugin reload run serve service session stats uninstall update upgrade",
            "--completions --mini --wizard",
            "--server -s --session -p --prompt -m --model --agent --log-level --replay-limit",
        ),
        Agent::Codex => (
            "agents exec e review login logout mcp plugin app-server remote-control completion update doctor sandbox debug apply a queue archive delete migrate-rollouts migrate-nfs-db unarchive cloud exec-server features help",
            "",
            "-c --config -i --image -m --model --local-provider -s --sandbox -a --ask-for-approval -C --cd --add-dir --enable --disable -p --profile --remote --remote-auth-token-env",
        ),
        Agent::Claude => (
            "agents attach auth auto-mode brief channels commands config doctor extensions gateway import install logs mcp plugin plugins project purge respawn rm setup-token stop kill ultrareview update upgrade help",
            "-p --print --bg --background --cloud --output-format --input-format --sdk-url --init-only --tmux",
            "-r --resume --session-id --model --settings --permission-mode --effort --agent -n --name --system-prompt --append-system-prompt",
        ),
        Agent::Gemini => (
            "acp extension extensions gemma hook hooks mcp models skill skills help get-install-command",
            "-p --prompt --list-sessions --delete-session --list-extensions --list-models -l -o --output-format --acp --experimental-acp",
            "-r --resume -m --model --approval-mode --session-id --session-file --prompt-interactive -i -w --worktree -e --extensions --policy --admin-policy --include-directories --allowed-mcp-server-names --allowed-tools",
        ),
        Agent::Shell => return None,
    };
    let mut args = args.iter().copied().peekable();
    let mut first_positional = true;
    let mut ui = ChatUi::Standard;
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let (flag, value) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        if matches!(flag, "--help" | "-h" | "--version" | "-V" | "-v")
            || headless
                .split_ascii_whitespace()
                .any(|option| option == flag)
            || (agent == Agent::Omp
                && flag == "--mode"
                && value.or(args.peek().copied()) != Some("text"))
        {
            return None;
        }
        if flag.starts_with('-') {
            if value.is_none() && valued.split_ascii_whitespace().any(|option| option == flag) {
                args.next_if(|next| !next.starts_with('-'));
            }
        } else if first_positional {
            if commands
                .split_ascii_whitespace()
                .any(|command| command == arg)
            {
                return None;
            }
            if agent == Agent::OpenCode && arg == "mini" {
                ui = ChatUi::OpenCodeMini;
            }
            first_positional = false;
        }
    }
    Some(ui)
}

fn omp_plugin_usage(args: &[&str]) -> bool {
    match args {
        [
            "marketplace",
            "add" | "list" | "remove" | "rm" | "update",
            ..,
        ] => true,
        [
            "discover" | "disable" | "enable" | "extensions" | "list" | "marketplace" | "remove"
            | "uninstall" | "upgrade",
            rest @ ..,
        ] => {
            rest.is_empty()
                || rest
                    .iter()
                    .any(|arg| !arg.starts_with('-') && arg.contains('@'))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;
    use std::sync::mpsc;

    #[test]
    fn native_launches_require_exact_chat_ids() {
        let socket = Path::new("/unused.socket");
        for kind in ["codex", "claude", "gemini"] {
            assert!(command(kind, 7, socket, Some(Resume::Chat("old")), None).is_err());
            assert!(command(kind, 7, socket, Some(Resume::Continue), None).is_err());
        }
        assert!(command("shell", 7, socket, None, None).is_err());
        assert!(command("unknown", 7, socket, None, None).is_err());
    }

    #[test]
    fn omp_and_opencode_auto_approve_fresh_and_resumed_chats() {
        let assets = tempfile::tempdir().unwrap();
        let socket = assets.path().join("agent.sock");
        let chat = "/workspace/saved chat.jsonl";
        let check = |kind, flag, cases: &[(Option<Resume>, &[&str])]| {
            for &(resume, selection) in cases {
                let (_, args, _) = launch(kind, 1, &socket, resume, None, assets.path()).unwrap();
                let args: Vec<_> = args.iter().map(String::as_str).collect();
                assert_eq!(
                    args.iter().filter(|&&arg| arg == flag).count(),
                    1,
                    "{args:?}"
                );
                assert!(args.ends_with(selection), "{args:?}");
            }
        };
        check(
            "omp",
            "--auto-approve",
            &[
                (None, &[]),
                (Some(Resume::Chat(chat)), &["--resume", chat]),
                (Some(Resume::Interrupted(chat)), &["--restore", chat]),
                (Some(Resume::Continue), &["--continue"]),
            ],
        );
        check(
            "opencode",
            "--auto",
            &[
                (None, &[]),
                (Some(Resume::Chat("ses_saved")), &["--session", "ses_saved"]),
                (Some(Resume::Continue), &["--continue"]),
            ],
        );
    }

    fn send(socket: &Path, frame: &[u8]) -> bool {
        let mut client = UnixStream::connect(socket).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        client.write_all(frame).unwrap();
        let mut ack = [0];
        client.read_exact(&mut ack).is_ok() && ack == *b"\n"
    }

    #[test]
    fn agents_are_told_where_their_scratch_goes() {
        // `launch` is `command` without installing the assets in the real data folder.
        let assets = tempfile::tempdir().unwrap();
        let socket = assets.path().join("agent.sock");
        let scratch = Scratch {
            dir: PathBuf::from("/var/tmp/crit-u/app-0123456789abcdef01234567"),
            note: "Scratch space: under $TMPDIR (/var/tmp/crit-u/app-0123456789abcdef01234567)."
                .into(),
        };
        let note = ("CRIT_SANDBOX_NOTE".to_owned(), scratch.note.clone());
        let (program, args, env) =
            launch("omp", 7, &socket, None, Some(&scratch), assets.path()).unwrap();
        assert_eq!(program, "omp");
        let flag = args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("OMP gets the note as a system-prompt addition");
        assert_eq!(args[flag + 1], scratch.note);
        assert!(env.contains(&note), "{env:?}");

        let (program, args, env) =
            launch("opencode", 7, &socket, None, Some(&scratch), assets.path()).unwrap();
        assert_eq!(program, "opencode");
        let flagged = |args: &[String]| args.iter().any(|arg| arg == "--append-system-prompt");
        assert!(!flagged(&args), "{args:?}");
        assert!(env.contains(&note), "{env:?}");

        // Without a sandbox there is nothing to say.
        let (_, args, env) = launch("omp", 7, &socket, None, None, assets.path()).unwrap();
        let noted = env.iter().any(|(name, _)| name == "CRIT_SANDBOX_NOTE");
        assert!(!flagged(&args) && !noted, "{args:?} {env:?}");
    }

    /// `runtime_env` for agent `kind` with its assets in `directory`, given Crit's environment
    /// as `pairs` and whether the agent's executable ships the GC-marker option.
    fn runtime(
        kind: &str,
        directory: &str,
        pairs: &[(&str, &str)],
        ships: bool,
    ) -> HashMap<String, String> {
        let inherited = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        };
        runtime_env(kind, Path::new(directory), inherited, |_| ships)
            .into_iter()
            .collect()
    }

    #[test]
    fn agents_get_runtime_settings_unless_crits_environment_has_them() {
        let assets = "/data/crit/integrations";
        for kind in ["omp", "opencode"] {
            let env = runtime(kind, assets, &[], true);
            assert_eq!(env["BUN_GC_TIMER_INTERVAL"], "10000");
            assert_eq!(env["BUN_JSC_numberOfGCMarkers"], "2");
            // Bun exits on a JavaScriptCore option it lacks: only one that ships it gets it.
            let env = runtime(kind, assets, &[], false);
            assert_eq!(env["BUN_GC_TIMER_INTERVAL"], "10000");
            assert!(!env.contains_key("BUN_JSC_numberOfGCMarkers"), "{env:?}");
            // The executable asked about is the agent's own...
            runtime_env(
                kind,
                Path::new(assets),
                |_| None,
                |program| {
                    assert_eq!(program, kind);
                    true
                },
            );
            // ...and it is not even read when the user set the option: their values stand.
            let user = |name: &str| name.starts_with("BUN_").then(|| OsString::from("1"));
            let env = runtime_env(kind, Path::new(assets), user, |_| panic!("asked"));
            assert!(
                env.iter().all(|(name, _)| !name.starts_with("BUN_")),
                "{env:?}"
            );
        }
        // Only OMP gets the overlay. Overlays the user lists come after Crit's, so theirs win.
        let overlay = "/data/crit/integrations/omp-overlay.yml";
        let files = |kind: &str, pairs: &[(&str, &str)]| {
            runtime(kind, assets, pairs, false).remove("PI_CONFIG_FILES")
        };
        assert_eq!(files("omp", &[]).as_deref(), Some(overlay));
        assert_eq!(files("opencode", &[]), None);
        let theirs = [("PI_CONFIG_FILES", "/home/u/a.yml:b.yml")];
        assert_eq!(
            files("omp", &theirs),
            Some(format!("{overlay}:/home/u/a.yml:b.yml"))
        );
        assert_eq!(files("opencode", &theirs), None);
        assert_eq!(
            files("omp", &[("PI_CONFIG_FILES", "")]).as_deref(),
            Some(overlay)
        );
        // A list Crit cannot extend stays the user's, and a path the list cannot hold is left
        // out.
        let unreadable = |name: &str| {
            (name == "PI_CONFIG_FILES").then(|| OsString::from_vec(b"/\xff.yml".to_vec()))
        };
        let env = runtime_env("omp", Path::new(assets), unreadable, |_| false);
        assert!(
            env.iter().all(|(name, _)| name != "PI_CONFIG_FILES"),
            "{env:?}"
        );
        assert!(!runtime("omp", "/data:crit", &[], false).contains_key("PI_CONFIG_FILES"));
    }

    #[test]
    fn omp_panes_get_an_overlay_that_turns_off_what_crit_never_shows() {
        let assets = tempfile::tempdir().unwrap();
        let socket = assets.path().join("agent.sock");
        let overlay = assets.path().join("omp-overlay.yml");
        let listed = |env: &[(String, String)]| {
            env.iter()
                .find(|(name, _)| name == "PI_CONFIG_FILES")
                .map(|(_, files)| files.clone())
        };
        let (_, _, env) = launch("opencode", 7, &socket, None, None, assets.path()).unwrap();
        assert_eq!(listed(&env), None);
        assert!(!overlay.exists());
        let (_, _, env) = launch("omp", 7, &socket, None, None, assets.path()).unwrap();
        // Crit's own environment may list overlays as well, inside an OMP pane say: they follow.
        let files = listed(&env).expect("OMP gets the overlay");
        assert_eq!(files.split(':').next(), overlay.to_str());
        assert!(fs::symlink_metadata(&overlay).unwrap().is_file());
    }

    #[test]
    fn agents_are_found_in_path_as_their_spawn_finds_them() {
        let temp = tempfile::tempdir().unwrap();
        let folders = ["plain", "folder", "runnable"].map(|name| temp.path().join(name));
        for folder in &folders {
            fs::create_dir(folder).unwrap();
        }
        let [plain, folder, runnable] = &folders;
        // A file that may not run, or a folder of the name, is not what a spawn runs.
        fs::write(plain.join("omp"), "").unwrap();
        fs::create_dir(folder.join("omp")).unwrap();
        fs::write(runnable.join("omp"), "").unwrap();
        fs::set_permissions(runnable.join("omp"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths(&folders).unwrap();
        assert_eq!(find_in_path("omp", &path), Some(runnable.join("omp")));
        assert_eq!(find_in_path("opencode", &path), None);
        // A relative folder resolves from the pane's own folder, which is not known here.
        let path = std::env::join_paths([Path::new("bin"), runnable.as_path()]).unwrap();
        assert_eq!(find_in_path("omp", &path), None);
        let path = std::env::join_paths([runnable.as_path(), Path::new("bin")]).unwrap();
        assert_eq!(find_in_path("omp", &path), Some(runnable.join("omp")));
    }

    #[test]
    fn executables_are_read_for_the_gc_marker_option_until_they_change() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path().join("agent");
        // Across the end of the first read, the name is only found with the bytes kept from it.
        let start = SCAN_CHUNK - 10;
        let mut bytes = vec![b'x'; SCAN_CHUNK + 64];
        bytes[start..start + GC_MARKERS_NAME.len()].copy_from_slice(GC_MARKERS_NAME);
        fs::write(&agent, &bytes).unwrap();
        assert!(knows_gc_markers(&agent));
        // The answer stands while the file keeps its device, inode, size and modification
        // time...
        let modified = fs::metadata(&agent).unwrap().modified().unwrap();
        bytes[start] = b'x';
        fs::write(&agent, &bytes).unwrap();
        let file = OpenOptions::new().write(true).open(&agent).unwrap();
        file.set_modified(modified).unwrap();
        assert!(
            knows_gc_markers(&agent),
            "an unchanged file is not read again"
        );
        // ...and a file that changed, if only by a nanosecond, is read again.
        file.set_modified(modified + Duration::from_nanos(1))
            .unwrap();
        assert!(!knows_gc_markers(&agent));
        // Another option, or the name without its NULs, is not the option.
        fs::write(
            &agent,
            b"\0JSC_numberOfGCMarkersMax\0JSC_numberOfGCMarkers numberOfGCMarkers\0",
        )
        .unwrap();
        assert!(!knows_gc_markers(&agent));
        // Neither a missing file nor a FIFO, which must not block the launch, is read.
        assert!(!knows_gc_markers(&temp.path().join("missing")));
        let fifo = temp.path().join("fifo");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o700) }, 0);
        assert!(!knows_gc_markers(&fifo));
    }

    #[test]
    fn a_name_split_across_reads_is_found() {
        /// Yields at most five bytes a read, so that every match spans reads.
        struct Trickle<'a>(&'a [u8]);
        impl Read for Trickle<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = buffer.len().min(self.0.len()).min(5);
                buffer[..count].copy_from_slice(&self.0[..count]);
                self.0 = &self.0[count..];
                Ok(count)
            }
        }
        for offset in 0..10 {
            let mut bytes = vec![b'x'; offset];
            bytes.extend_from_slice(GC_MARKERS_NAME);
            assert!(
                contains(Trickle(&bytes), GC_MARKERS_NAME).unwrap(),
                "{offset}"
            );
            bytes.pop();
            assert!(
                !contains(Trickle(&bytes), GC_MARKERS_NAME).unwrap(),
                "{offset}"
            );
        }
    }

    #[test]
    fn identity_only_updates_and_authoritative_clear_are_not_duplicates() {
        let (tx, rx) = mpsc::sync_channel(4);
        let server = start(tx).unwrap();
        for resume in [
            json!({"status": "selected", "identity": "/sessions/first.jsonl"}),
            json!({"status": "selected", "identity": "/sessions/second.jsonl"}),
            json!({"status": "clear"}),
            json!({"status": "unknown"}),
        ] {
            let mut frame = serde_json::to_vec(&json!({
                "session": 7, "state": "idle", "message": null, "resume": resume,
            }))
            .unwrap();
            frame.push(b'\n');
            assert!(send(&server.socket_path, &frame));
            let crate::event::Event::Agent(update, _) =
                rx.recv_timeout(Duration::from_secs(1)).unwrap()
            else {
                panic!("expected identity update");
            };
            assert_eq!(serde_json::to_value(update.resume).unwrap(), resume);
            assert!(send(&server.socket_path, &frame));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn omp_restore_refuses_missing_empty_and_invalid_session_files() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("exact chat ' name.jsonl");
        let identity = file.to_str().unwrap();
        assert!(validate_resume("omp", identity).is_err());
        fs::write(&file, "").unwrap();
        assert!(validate_resume("omp", identity).is_err());
        fs::write(&file, "{\"type\":\"message\"}\n").unwrap();
        assert!(validate_resume("omp", identity).is_err());
        fs::write(
            &file,
            "{\"type\":\"session\",\"version\":3,\"id\":\"exact\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        assert!(validate_resume("omp", identity).is_ok());
        fs::write(&file, "{\"type\":\"title\",\"v\":1,\"title\":\"Chat\",\"updatedAt\":\"2026-10-11\",\"pad\":\"\"}\n{\"type\":\"session\",\"id\":\"legacy\"}\n").unwrap();
        assert!(validate_resume("omp", identity).is_ok());
        assert!(validate_resume("omp", "relative.jsonl").is_err());
    }

    #[test]
    fn opencode_batch_query_escapes_and_dedupes() {
        assert_eq!(
            opencode_chat_query(&["ses_a", "it's", "ses_a", "", "nul\0", "ses_b"], &[]).as_deref(),
            Some("SELECT id, NULL AS folder FROM session_v2 WHERE id IN ('ses_a','it''s','ses_b')")
        );
        // Folders without a remembered chat ask for their newest chat no saved pane names.
        assert_eq!(
            opencode_chat_query(&["ses_a"], &["/w/it's", "/w/b", "/w/it's", ""]).as_deref(),
            Some(
                "SELECT id, NULL AS folder FROM session_v2 WHERE id IN ('ses_a') UNION ALL \
                 SELECT id, directory AS folder FROM (SELECT id, directory, row_number() OVER \
                 (PARTITION BY directory ORDER BY time_updated DESC) AS position FROM session_v2 \
                 WHERE directory IN ('/w/it''s','/w/b') AND parent_id IS NULL AND \
                 time_archived IS NULL AND id NOT IN ('ses_a')) WHERE position = 1"
            )
        );
        assert_eq!(
            opencode_chat_query(&[], &["/w/b"]).as_deref(),
            Some(
                "SELECT id, directory AS folder FROM (SELECT id, directory, row_number() OVER \
                 (PARTITION BY directory ORDER BY time_updated DESC) AS position FROM session_v2 \
                 WHERE directory IN ('/w/b') AND parent_id IS NULL AND time_archived IS NULL) \
                 WHERE position = 1"
            )
        );
        assert_eq!(opencode_chat_query(&[], &[]), None);
        assert_eq!(
            opencode_chat_query(&["", &"x".repeat(4097)], &["nul\0"]),
            None
        );
        // Nothing to ask means no `opencode` call at all.
        let chats = opencode_chats(&[], &[]).unwrap();
        assert!(chats.existing.is_empty() && chats.latest.is_empty());
        // Resume validation no longer asks OpenCode; only the identity is checked here.
        assert!(validate_resume("opencode", "ses_a").is_ok());
        assert!(validate_resume("opencode", "").is_err());
    }

    #[test]
    fn opencode_chats_sqlite_reads_only_the_v2_session_table() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("opencode.db");
        // OpenCode keeps the file in WAL mode and commits while crit restores. This writer
        // stays open, so its rows sit in the WAL, which an `immutable` read would not see.
        let writer = Connection::open(&database).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL; \
                 CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, parent_id TEXT, \
                 time_archived INTEGER, time_updated INTEGER); \
                 INSERT INTO session VALUES ('ses_legacy', '/w/a', NULL, NULL, 9999); \
                 CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, parent_id TEXT, \
                 time_archived INTEGER, time_updated INTEGER); \
                 INSERT INTO session_v2 VALUES \
                 ('ses_saved', '/w/a', NULL, NULL, 300), \
                 ('ses_old', '/w/a', NULL, NULL, 100), \
                 ('ses_new', '/w/a', NULL, NULL, 200), \
                 ('ses_archived', '/w/a', NULL, 1, 400), \
                 ('ses_child', '/w/a', 'ses_new', NULL, 500), \
                 ('ses_elsewhere', '/w/b', NULL, NULL, 600), \
                 ('ses_nested', '/w/a/child', NULL, NULL, 900)",
            )
            .unwrap();
        let query =
            opencode_chat_query(&["ses_saved", "ses_gone", "ses_legacy"], &["/w/a"]).unwrap();
        let chats = opencode_chats_sqlite(&database, &query).unwrap();
        // Only the saved chat that exists is reported. The folder's newest chat is neither
        // that one (its own pane reopens it) nor an archived, child or other folder's chat.
        assert_eq!(chats.existing, HashSet::from(["ses_saved".to_owned()]));
        assert_eq!(
            chats.latest,
            HashMap::from([("/w/a".to_owned(), "ses_new".to_owned())])
        );
        writer
            .execute_batch("INSERT INTO session_v2 VALUES ('ses_next', '/w/a', NULL, NULL, 700)")
            .unwrap();
        let chats = opencode_chats_sqlite(&database, &query).unwrap();
        assert_eq!(chats.latest["/w/a"], "ses_next");
        // After a restart OpenCode is not running: no writer, no WAL beside the file.
        drop(writer);
        let chats = opencode_chats_sqlite(&database, &query).unwrap();
        assert_eq!(chats.latest["/w/a"], "ses_next");
    }

    #[test]
    fn opencode_chats_falls_back_when_the_database_is_unusable() {
        let temp = tempfile::tempdir().unwrap();
        let query = opencode_chat_query(&["ses_a"], &["/w/a"]).unwrap();
        let read = |name: &str| opencode_chats_sqlite(&temp.path().join(name), &query);
        assert!(read("missing.db").is_none());
        // Looking for the file must not create it.
        assert!(!temp.path().join("missing.db").exists());
        fs::write(
            temp.path().join("garbage.db"),
            "not a database ".repeat(1000),
        )
        .unwrap();
        assert!(read("garbage.db").is_none());
        // A database that is not OpenCode's, and one with only the obsolete V1 session table.
        Connection::open(temp.path().join("other.db"))
            .unwrap()
            .execute_batch("CREATE TABLE project (id TEXT)")
            .unwrap();
        assert!(read("other.db").is_none());
        Connection::open(temp.path().join("old.db"))
            .unwrap()
            .execute_batch("CREATE TABLE session (id TEXT, directory TEXT)")
            .unwrap();
        assert!(read("old.db").is_none());
    }

    #[test]
    fn opencode_api_discovery_pages_and_preserves_exact_resume_rules() {
        let row = |id, directory, updated, parent, archived| {
            serde_json::json!({
                "id": id, "location": {"directory": directory},
                "time": {"updated": updated, "archived": archived}, "parentID": parent
            })
        };
        let mut calls = Vec::new();
        let chats = opencode_chats_api(&["ses_saved", "ses_child"], &["/w/a"], |cursor| {
            calls.push(cursor.map(str::to_owned));
            Ok(match cursor {
                None => serde_json::json!({
                    "data": [
                        row("ses_nested", "/w/a/nested", 900, None::<&str>, None::<i64>),
                        row("ses_archived", "/w/a", 800, None, Some(1)),
                        row("ses_child", "/w/a", 700, Some("ses_saved"), None),
                        row("ses_saved", "/w/a", 600, None, None),
                        row("ses_new", "/w/a", 500, None, None)
                    ], "cursor": {"next": "page2"}
                }),
                Some("page2") => serde_json::json!({
                    "data": [
                        row("ses_newest", "/w/a", 650, None, None),
                        row("ses_old", "/w/a", 100, None, None)
                    ]
                }),
                _ => panic!("unexpected cursor"),
            })
        })
        .unwrap();
        assert_eq!(calls, [None, Some("page2".to_owned())]);
        assert_eq!(
            chats.existing,
            HashSet::from(["ses_saved".to_owned(), "ses_child".to_owned()])
        );
        assert_eq!(
            chats.latest,
            HashMap::from([("/w/a".to_owned(), "ses_newest".to_owned())])
        );
        let empty = opencode_chats_api(&["ses_missing"], &["/empty"], |_| {
            Ok(serde_json::json!({"data": []}))
        })
        .unwrap();
        assert!(empty.existing.is_empty() && empty.latest.is_empty());
    }

    #[test]
    fn opencode_api_stops_on_the_last_explicit_chat_or_exhausts_missing_ids() {
        for (ids, found, pages) in [
            (vec!["child", "child", ""], vec!["child"], 1),
            (
                vec!["child", "archived", "bad\0id"],
                vec!["child", "archived"],
                2,
            ),
            (vec!["child", "missing"], vec!["child"], 3),
        ] {
            let mut calls = 0;
            let chats = opencode_chats_api(&ids, &[""], |cursor| {
                calls += 1;
                Ok(match cursor {
                    None => serde_json::json!({
                        "data": [{"id": "child", "parentID": "parent"}, {"id": "child", "parentID": "parent"}],
                        "cursor": {"next": "second"}
                    }),
                    Some("second") => serde_json::json!({
                        "data": [{"id": "archived", "time": {"archived": 1}}],
                        "cursor": {"next": "third"}
                    }),
                    Some("third") => serde_json::json!({"data": []}),
                    _ => panic!("unexpected cursor"),
                })
            })
            .unwrap();
            assert_eq!(calls, pages);
            assert_eq!(
                chats.existing,
                found.into_iter().map(str::to_owned).collect()
            );
        }
    }

    #[test]
    fn opencode_api_checks_the_rest_of_the_completion_page_and_its_cursor() {
        for (page, error) in [
            (
                serde_json::json!({"data": [{"id": "saved"}, {}]}),
                "no identity",
            ),
            (
                serde_json::json!({"data": [{"id": "saved"}, {"id": "other"}]}),
                "no directory",
            ),
            (
                serde_json::json!({"data": [{"id": "saved"}], "cursor": {"next": 1}}),
                "invalid cursor",
            ),
            (
                serde_json::json!({"data": [{"id": "saved"}], "cursor": {"next": "second"}}),
                "repeated a cursor",
            ),
        ] {
            let mut calls = 0;
            let failure = opencode_chats_api(&["saved"], &[], |cursor| {
                calls += 1;
                Ok(match cursor {
                    None => serde_json::json!({"data": [], "cursor": {"next": "second"}}),
                    Some("second") => page.clone(),
                    _ => panic!("unexpected cursor"),
                })
            })
            .unwrap_err();
            assert_eq!(calls, 2);
            assert!(failure.to_string().contains(error), "{failure}");
        }
    }

    #[test]
    fn opencode_api_discovery_reports_errors_instead_of_missing_chats() {
        assert!(
            opencode_chats_api(&["ses_saved"], &[], |_| { bail!("server unavailable") })
                .unwrap_err()
                .to_string()
                .contains("server unavailable")
        );
        for response in [
            serde_json::json!({}),
            serde_json::json!({"data": [{}]}),
            serde_json::json!({"data": [], "cursor": {"next": 1}}),
            serde_json::json!({"data": [], "cursor": {"next": "same"}}),
        ] {
            assert!(opencode_chats_api(&["ses_saved"], &[], |_| Ok(response.clone())).is_err());
        }
    }

    #[test]
    fn only_interactive_agent_tuis_are_adopted() {
        assert_eq!(agent_tui(&["opencode"]), Some("opencode"));
        assert_eq!(agent_tui(&["/bin/opencode.exe", "mini"]), Some("opencode"));
        assert_eq!(
            agent_tui(&["/bin/opencode2", "--session", "ses_a"]),
            Some("opencode")
        );
        for subcommand in ["api", "pair", "reload", "service", "update"] {
            assert_eq!(agent_tui(&["opencode", subcommand]), None);
        }
        assert_eq!(
            agent_tui(&["/bin/opencode", "-s", "ses_a", "-m", "p/m", "."]),
            Some("opencode")
        );
        assert_eq!(agent_tui(&["opencode", "run", "hi"]), None);
        assert_eq!(
            agent_tui(&["opencode", "--log-level", "INFO", "serve"]),
            None
        );
        assert_eq!(agent_tui(&["opencode", "--mini"]), None);
        // npm's launcher is not the agent; its child, the real binary, is.
        assert_eq!(
            agent_tui(&["node", "/lib/node_modules/opencode-ai/bin/opencode"]),
            None
        );
        assert_eq!(agent_tui(&["omp"]), Some("omp"));
        assert_eq!(agent_tui(&["/usr/bin/omp", "--continue"]), Some("omp"));
        assert_eq!(agent_tui(&["omp", "update"]), None);
        assert_eq!(agent_tui(&["omp", "-p", "a prompt"]), None);
        for argv in [
            vec!["codex"],
            vec!["/bin/sh", "/opt/bin/codex"],
            vec!["codex", "resume", "b834a7f1-8b85-4abe-b46e-d9f2472abb0f"],
            vec!["codex", "--no-daemon", "fork", "--last"],
            vec!["codex", "--remote", "unix://", "resume", "--last"],
        ] {
            assert_eq!(agent_tui(&argv), Some("codex"));
        }
        for argv in [
            vec!["claude"],
            vec!["claude", "--resume", "fixture"],
            vec!["claude", "--session-id", "fixture"],
            vec!["node", "/lib/node_modules/@anthropic-ai/claude-code/cli.js"],
        ] {
            assert_eq!(agent_tui(&argv), Some("claude"));
        }
        for argv in [
            vec!["gemini", "-r", "uuid"],
            vec![
                "node",
                "/opt/node_modules/@google/gemini-cli/bundle/gemini.js",
            ],
            vec!["node", "/usr/local/bin/gemini", "--resume=uuid"],
        ] {
            assert_eq!(agent_tui(&argv), Some("gemini"));
        }
        for argv in [
            vec![
                "codex",
                "--config",
                "model=local",
                "exec",
                "resume",
                "--last",
            ],
            vec!["codex", "app-server"],
            vec!["/bin/sh", "/opt/bin/codex", "exec"],
            vec!["codex", "--remote", "unix://", "exec"],
            vec!["claude", "--resume", "--print", "fixture"],
            vec!["claude", "mcp", "serve"],
            vec!["gemini", "--approval-mode", "auto_edit", "--prompt=hi"],
            vec!["gemini", "--list-sessions"],
            vec!["gemini", "mcp", "list"],
            vec!["node", "/opt/another-tool/gemini.js"],
        ] {
            assert_eq!(agent_tui(&argv), None, "{argv:?}");
        }
        assert_eq!(agent_tui(&["fish"]), None);
        assert_eq!(agent_tui(&[]), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn any_member_of_the_foreground_group_can_be_the_agent() {
        use std::os::unix::process::CommandExt;
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path().join("opencode");
        std::os::unix::fs::symlink("/bin/sleep", &agent).unwrap();
        // A launcher whose child is the agent, as npm's wrapper is.
        let mut launcher = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("'{}' 60 & wait", agent.display()))
            .process_group(0)
            .spawn()
            .unwrap();
        let mut plain = std::process::Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let group = launcher.id() as libc::pid_t;
        let deadline = Instant::now() + Duration::from_secs(5);
        let groups = [(group, 4), (plain.id() as libc::pid_t, 5)];
        while adopted_agents(groups).is_empty() {
            assert!(
                Instant::now() < deadline,
                "the launched agent was never found"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let found = adopted_agents(groups);
        assert_eq!(found.len(), 1);
        assert_eq!(found[&4].kind, "opencode");
        assert_eq!(found[&4].resume, ResumeUpdate::Unknown);
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let _ = plain.kill();
        let _ = launcher.wait();
        let _ = plain.wait();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn adopted_claude_uses_the_live_registration_after_a_chat_switch() {
        use std::os::unix::process::CommandExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config = root.join("custom-claude");
        fs::create_dir_all(config.join("sessions")).unwrap();
        fs::create_dir_all(config.join("projects/test")).unwrap();
        let current = "0191567d-af14-7ae2-84cb-b2da6706586b";
        fs::write(
            config.join(format!("projects/test/{current}.jsonl")),
            "fixture",
        )
        .unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg0("claude")
            .arg("60")
            .env("CLAUDE_CONFIG_DIR", &config)
            .current_dir(root)
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        fs::write(
            config.join(format!("sessions/{pid}.json")),
            json!({
                "pid": pid, "procStart": crate::terminal::process_start(pid).unwrap().to_string(),
                "sessionId": current, "cwd": root
            })
            .to_string(),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let agent = loop {
            if let Some(agent) = adopted_agents([(pid as libc::pid_t, 9)]).remove(&9) {
                break Some(agent);
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let _ = child.kill();
        child.wait().unwrap();
        let agent = agent.expect("the foreground Claude process was never visible");
        assert_eq!(agent.pid, pid);
        assert_eq!(agent.kind, "claude");
        assert_eq!(agent.resume, ResumeUpdate::Selected(current.into()));
        assert_eq!(agent.cwd.as_deref(), Some(root));
    }

    #[test]
    fn malformed_clients_and_duplicates_cannot_replace_another_session() {
        let (tx, rx) = mpsc::sync_channel(4);
        let server = start(tx).unwrap();
        let path = server.socket_path.clone();
        let directory = server.directory.clone();
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!send(&path, b"{\"session\":7,\"state\":\"bogus\"}\n"));
        assert!(!send(&path, b"{\"session\":\"7\",\"state\":\"idle\"}\n"));
        assert!(rx.try_recv().is_err());
        let first = b"{\"session\":18446744073709551615,\"state\":\"working\",\"message\":null}\n";
        assert!(send(&path, first));
        let crate::event::Event::Agent(update, _) =
            rx.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!("expected lifecycle update");
        };
        assert_eq!(update.session, u64::MAX);
        assert_eq!(update.state, AgentState::Working);
        assert!(send(&path, first));
        assert!(rx.try_recv().is_err());
        assert!(send(
            &path,
            b"{\"session\":7,\"state\":\"blocked\",\"message\":\"Approval\"}\n"
        ));
        let crate::event::Event::Agent(update, _) =
            rx.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!("expected lifecycle update");
        };
        assert_eq!(update.session, 7);
        assert_eq!(update.state, AgentState::Blocked);
        drop(server);
        assert!(!path.exists());
        assert!(!directory.exists());
    }

    #[test]
    fn unterminated_frame_is_bounded_and_drop_wakes_backpressure() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client
            .write_all(b"{\"session\":1,\"state\":\"idle\"}")
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(read_update(&mut server).is_err());
        let (tx, _rx) = mpsc::sync_channel(0);
        let integration = start(tx).unwrap();
        let mut client = UnixStream::connect(&integration.socket_path).unwrap();
        client
            .write_all(b"{\"session\":1,\"state\":\"idle\"}\n")
            .unwrap();
        drop(integration);
    }

    #[test]
    fn shutdown_socket_wakes_idle_worker_and_takes_priority_over_clients() {
        let (listener, mut client) = UnixStream::pair().unwrap();
        let (waker, shutdown) = UnixStream::pair().unwrap();
        client.write_all(b"x").unwrap();
        assert!(wait_for_client(listener.as_raw_fd(), &shutdown).unwrap());
        let _inherited = waker.try_clone().unwrap();
        waker.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(!wait_for_client(listener.as_raw_fd(), &shutdown).unwrap());

        let (listener, _client) = UnixStream::pair().unwrap();
        let (waker, shutdown) = UnixStream::pair().unwrap();
        let (done, finished) = mpsc::channel();
        let worker = thread::spawn(move || {
            done.send(wait_for_client(listener.as_raw_fd(), &shutdown))
                .unwrap();
        });
        assert!(matches!(
            finished.recv_timeout(Duration::from_millis(25)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        waker.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(
            !finished
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap()
        );
        worker.join().unwrap();
    }

    #[test]
    fn drop_returns_after_socket_path_is_removed() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let server = start(tx).unwrap();
        // An acked round trip proves the worker is serving clients.
        assert!(send(
            &server.socket_path,
            b"{\"session\":1,\"state\":\"idle\"}\n"
        ));
        let directory = server.directory.clone();
        fs::remove_file(&server.socket_path).unwrap();
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            drop(server);
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(1))
            .expect("drop must not hang once the socket path is gone");
        assert!(!directory.exists());
    }

    #[test]
    fn start_in_skips_bases_that_cannot_hold_the_directory() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let missing = temp.path().join("missing");
        let (tx, _rx) = mpsc::sync_channel(1);
        let server = start_in(tx, &[missing.clone(), temp.path().to_path_buf()]).unwrap();
        assert!(server.socket_path.starts_with(temp.path()));
        assert!(UnixStream::connect(&server.socket_path).is_ok());
        let (tx, _rx) = mpsc::sync_channel(1);
        let error = start_in(tx, std::slice::from_ref(&missing)).err().unwrap();
        assert!(format!("{error:#}").contains(missing.to_str().unwrap()));
    }

    #[test]
    fn start_in_skips_bases_too_deep_for_the_socket_path() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        // Leave the fallback short even when the test runner itself uses a nested TMPDIR.
        let deep = temp.path().join("d".repeat(SOCKET_PATH_MAX));
        fs::create_dir(&deep).unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let server = start_in(tx, &[deep.clone(), temp.path().to_path_buf()]).unwrap();
        assert!(server.socket_path.starts_with(temp.path()));
        assert!(!server.socket_path.starts_with(&deep));
        assert!(UnixStream::connect(&server.socket_path).is_ok());
        assert_eq!(
            fs::read_dir(&deep).unwrap().count(),
            0,
            "nothing is left in the deep base"
        );
        let (tx, _rx) = mpsc::sync_channel(1);
        let error = start_in(tx, &[deep]).err().unwrap();
        assert!(format!("{error:#}").contains("longer than a Unix socket path"));
    }

    #[test]
    fn v2_package_injection_preserves_existing_plugins_and_options() {
        let mut config = parse_config(
            r#"{
                // V2 plugin options and all unrelated configuration survive.
                "plugins": [{"package":"./mine","options":{"token":"unchanged"}}, "package-name",],
                "model": "provider/model",
            }"#,
            "test",
        )
        .unwrap();
        add_plugin(&mut config, "file:///managed/crit").unwrap();
        add_plugin(&mut config, "file:///managed/crit").unwrap();
        assert_eq!(config["plugins"][0]["options"]["token"], "unchanged");
        assert_eq!(config["plugins"][1], "package-name");
        assert_eq!(config["plugins"][2], "file:///managed/crit");
        assert_eq!(config["plugins"].as_array().unwrap().len(), 3);
        assert_eq!(config["model"], "provider/model");
    }

    #[test]
    fn opencode_layout_overrides_only_the_sidebar() {
        let original = r#"{ // personal or work CLI overlay
            "theme": "nord", "tabs": {"mode":"on"},
            "session": {"sidebar":"auto", "scrollbar":true}
        }"#;
        let parse =
            |value: &str| serde_json::from_str::<Value>(&opencode_cli_layout(value)).unwrap();
        assert_eq!(
            parse(original),
            json!({"theme":"nord","tabs":{"mode":"on"},"session":{"sidebar":"hide","scrollbar":true}})
        );
        for value in ["", "bad json", r#"{"session":null}"#] {
            assert_eq!(parse(value), json!({"session":{"sidebar":"hide"}}));
        }
    }

    #[test]
    fn opencode_launch_uses_its_server_package() {
        let assets = tempfile::tempdir().unwrap();
        let (_, args, env) = launch(
            "opencode",
            1,
            Path::new("/socket"),
            None,
            None,
            assets.path(),
        )
        .unwrap();
        assert!(args.iter().any(|arg| arg == "--standalone"));
        let config: Value = serde_json::from_str(
            &env.iter()
                .find(|(name, _)| name == "OPENCODE_CONFIG_CONTENT")
                .unwrap()
                .1,
        )
        .unwrap();
        assert!(
            config["plugins"]
                .as_array()
                .unwrap()
                .contains(&json!(file_url(assets.path()).unwrap()))
        );
        assert!(!env.iter().any(|(name, _)| name == "OPENCODE_TUI_CONFIG"));
        let manifest: Value = serde_json::from_str(
            ASSETS
                .iter()
                .find(|(name, _)| *name == "package.json")
                .unwrap()
                .1,
        )
        .unwrap();
        assert_eq!(manifest["exports"]["."], "./opencode.js");
        assert_eq!(manifest["exports"]["./tui"], "./opencode-tui.js");
    }

    /// Explicit smoke test against an installed V2 binary; no credentials or live workspace.
    #[test]
    #[ignore = "requires installed OpenCode 2 and launches its private runtime"]
    fn opencode_v2_real_launch() {
        use std::net::TcpListener;
        use std::process::{Command, Stdio};
        let temp = tempfile::tempdir().unwrap();
        let assets = temp.path().join("plugin");
        fs::create_dir(&assets).unwrap();
        for (name, content) in ASSETS {
            fs::write(assets.join(name), content).unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        let has_tool = |request: &Value, name: &str| {
            request["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == name))
        };
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(90);
            let mut searched = false;
            while Instant::now() < deadline && !stop.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0; 8192];
                let body = loop {
                    let count = stream.read(&mut chunk).unwrap();
                    assert!(count > 0, "incomplete model request");
                    bytes.extend_from_slice(&chunk[..count]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]);
                        let length: usize = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse().unwrap())
                            })
                            .expect("model request content length");
                        if bytes.len() >= end + 4 + length {
                            break serde_json::from_slice::<Value>(
                                &bytes[end + 4..end + 4 + length],
                            )
                            .unwrap();
                        }
                    }
                };
                // OpenCode can defer a tool's signature until the model searches its namespace.
                let discover = !searched
                    && has_tool(&body, "execute")
                    && body["messages"].to_string().contains("- crit_check (");
                let (delta, reason) = if discover {
                    searched = true;
                    let args =
                        json!({"code": "return await search({namespace:'crit_check',limit:2})"});
                    (
                        json!({"role":"assistant","tool_calls":[{"index":0,"id":"crit-search","type":"function","function":{"name":"execute","arguments":args.to_string()}}]}),
                        "tool_calls",
                    )
                } else {
                    (
                        json!({"role":"assistant","content":"Crit V2 smoke passed"}),
                        "stop",
                    )
                };
                tx.send(body).unwrap();
                let event = json!({"id":"crit-smoke","object":"chat.completion.chunk","created":0,"model":"smoke","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
                let finish = json!({"id":"crit-smoke","object":"chat.completion.chunk","created":0,"model":"smoke","choices":[{"index":0,"delta":{},"finish_reason":reason}]});
                let body = format!("data: {event}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let (program, args, env) = launch(
            "opencode",
            1,
            &temp.path().join("agent.sock"),
            None,
            None,
            &assets,
        )
        .unwrap();
        let mut config: Value = serde_json::from_str(
            &env.iter()
                .find(|(name, _)| name == "OPENCODE_CONFIG_CONTENT")
                .unwrap()
                .1,
        )
        .unwrap();
        config["model"] = json!("crit-smoke/smoke");
        config["providers"] = json!({"crit-smoke":{"name":"Crit smoke","env":["CRIT_SMOKE_KEY"],"package":"@opencode/ai/providers/openai-compatible","settings":{"baseURL":format!("http://{address}/v1")},"models":{"smoke":{"name":"Smoke"}}}});
        let log = fs::File::create(temp.path().join("opencode.log")).unwrap();
        let mut command = Command::new(program);
        command
            .arg("run")
            .args(args)
            .args([
                "--format",
                "json",
                "--model",
                "crit-smoke/smoke",
                "Reply briefly.",
            ])
            .current_dir(temp.path())
            .envs(env)
            .env(
                "CRIT_BIN",
                std::env::current_exe()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("crit"),
            )
            .env("PWD", temp.path())
            .env("OPENCODE_CONFIG_CONTENT", config.to_string())
            .env(
                "CRIT_SANDBOX_NOTE",
                "CRIT_REAL_SMOKE_SANDBOX: keep scratch on disk, never /tmp",
            )
            .env("CRIT_SMOKE_KEY", "local-only")
            .env("CRIT_SANDBOX", temp.path().join("sandbox"))
            .env_remove("OPENCODE_SERVER_PASSWORD")
            .env_remove("OPENCODE_PASSWORD")
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        for name in [
            "XDG_STATE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
        ] {
            command.env(name, temp.path().join(name));
        }
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                panic!(
                    "OpenCode smoke timeout: {}",
                    fs::read_to_string(temp.path().join("opencode.log")).unwrap()
                );
            }
            thread::sleep(Duration::from_millis(50));
        };
        stopping.store(true, Ordering::Release);
        worker.join().unwrap();
        let output = fs::read_to_string(temp.path().join("opencode.log")).unwrap();
        assert!(status.success(), "{output}");
        let requests: Vec<_> = rx.try_iter().collect();
        assert!(
            requests.iter().any(|body| body["messages"]
                .to_string()
                .contains("CRIT_REAL_SMOKE_SANDBOX")),
            "sandbox note missing: {output}"
        );
        // Older versions list the signature up front. Deferred catalogs return it in
        // the tool response to the search above. General checking instructions contain neither.
        let offers_check = requests.iter().any(|body| {
            has_tool(body, "crit_check")
                || (has_tool(body, "execute")
                    && body["messages"].to_string().contains("tools.crit_check({"))
        });
        assert_eq!(
            offers_check,
            cfg!(target_os = "linux"),
            "unexpected availability of the Linux shared checker: {output}"
        );
        assert!(!output.contains("plugin.error"), "{output}");
        println!(
            "Real V2 launch succeeded; captured {} model requests with the sandbox note (crit_check={offers_check})",
            requests.len()
        );
    }

    #[test]
    fn saved_omp_fifo_is_rejected_without_waiting_for_a_writer() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session.jsonl");
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let started = Instant::now();
        let error = validate_resume("omp", path.to_str().unwrap()).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }
}
