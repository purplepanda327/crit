use crate::{integration::Launch, native_chat::is_uuid};
mod checkpoint;
mod turn;
pub(crate) mod viewport;
use anyhow::{Context, Result, ensure};
pub(crate) use checkpoint::prepare_checkpoint;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    env,
    ffi::OsString,
    fs, io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
pub(crate) use turn::checkpoint_needs_continuation;

#[cfg(target_os = "linux")]
use std::{
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    process::Stdio,
    time::Instant,
};

// A dedicated native pane consumes this marker before exec. Shell, custom and helper
// commands inherit neither this marker nor a managed backend selection.
const DIRECT_CODEX_PANE: &str = "CRIT_DIRECT_CODEX_PANE";

const BYPASS: &str = "--dangerously-bypass-approvals-and-sandbox";

pub fn launch(resume: Option<&str>, socket: &Path) -> Result<Launch> {
    // Linux resolves its shared backend inside the pane, where a cold daemon cannot stall the UI.
    #[cfg(target_os = "linux")]
    let (program, mut args) = (
        crate::platform::executable_argument()?,
        vec!["__codex".into()],
    );
    #[cfg(not(target_os = "linux"))]
    let (program, mut args) = ("codex".into(), shell_args(Path::new("codex"), &[]));
    if let Some(id) = resume {
        ensure!(is_uuid(id), "invalid Codex thread ID");
        args.extend(["resume".into(), id.into()]);
    }
    Ok((
        program,
        args,
        vec![
            ("CRIT_SOCKET".into(), socket.to_string_lossy().into_owned()),
            #[cfg(target_os = "macos")]
            (DIRECT_CODEX_PANE.into(), "1".into()),
        ],
    ))
}

pub fn run(args: &[OsString]) -> Result<()> {
    let binary = crate::updates::locate("codex")?.context("Codex is not installed")?;
    let parsed = args
        .iter()
        .map(|arg| arg.to_str().context("invalid Codex argument"))
        .collect::<Result<Vec<_>>>()?;
    let mut command = Command::new(&binary);
    let options = if crate::link::portable_checkout(&env::current_dir()?) {
        if let Some(endpoint) = viewport::start(&binary, &parsed) {
            viewport::client_options(&endpoint)
        } else {
            managed_local_options(&binary, &parsed)
        }
    } else {
        shell_args(&binary, &parsed)
    };
    Err(command
        .env_remove(viewport::SOCKET_ENV)
        .args(options)
        .args(args)
        .exec()
        .into())
}

fn managed_local_options(binary: &Path, args: &[&str]) -> Vec<String> {
    // The supervised TUI and its embedded server exit together at handoff.
    // Older CLIs without --no-daemon use the existing embedded title override.
    let mut options = local_options(false, args);
    if supports_no_daemon(binary) {
        options.insert(0, "--no-daemon".into());
    }
    options
}

fn supports_no_daemon(binary: &Path) -> bool {
    supports_option(binary, b"--no-daemon")
}

fn supports_option(binary: &Path, option: &[u8]) -> bool {
    let help = crate::terminal::output_within(
        Command::new(binary)
            .arg("--help")
            .env_remove(DIRECT_CODEX_PANE)
            .env_remove(viewport::SOCKET_ENV),
        "check Codex local backend",
        Duration::from_secs(2),
    );
    help.is_ok_and(|output| {
        output.status.success()
            && output
                .stdout
                .split(|b| b.is_ascii_whitespace())
                .any(|word| word == option)
    })
}

/// Called in the supervised pane child, before appending its original native arguments.
/// Project discovery and the bounded CLI probe both run outside the window's UI thread.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn prepare_direct_pane(command: &mut Command, args: &[OsString]) {
    let dedicated = env::var_os(DIRECT_CODEX_PANE).is_some_and(|value| value == "1");
    let portable =
        dedicated && env::current_dir().is_ok_and(|cwd| crate::link::portable_checkout(&cwd));
    let defaults = local_options(false, &[]);
    if portable
        && args
            .iter()
            .zip(&defaults)
            .all(|(a, b)| a == std::ffi::OsStr::new(b))
        && let Some(native_args) = args.get(defaults.len()..)
        && let Some(parsed) = native_args
            .iter()
            .map(|a| a.to_str())
            .collect::<Option<Vec<_>>>()
        && let Some(endpoint) = viewport::start(Path::new(command.get_program()), &parsed)
    {
        command
            .env_remove(DIRECT_CODEX_PANE)
            .env_remove(viewport::SOCKET_ENV)
            .args(viewport::client_options(&endpoint))
            .args(native_args);
        return;
    }
    prepare_direct_options(command, dedicated, || portable);
    command.env_remove(viewport::SOCKET_ENV).args(args);
}

#[cfg(any(target_os = "macos", test))]
fn prepare_direct_options(command: &mut Command, dedicated: bool, portable: impl FnOnce() -> bool) {
    command.env_remove(DIRECT_CODEX_PANE);
    if dedicated && portable() && supports_no_daemon(Path::new(command.get_program())) {
        command.arg("--no-daemon");
    }
}

// Native backend overrides and options which Codex disallows for an explicit remote.
#[cfg(target_os = "linux")]
fn native_backend(args: &[&str]) -> bool {
    args.iter()
        .copied()
        .take_while(|arg| *arg != "--")
        .any(|arg| {
            matches!(
                arg.split('=').next(),
                Some(
                    "--remote"
                        | "--no-daemon"
                        | "--config"
                        | "--profile"
                        | "--search"
                        | "--enable"
                        | "--disable"
                        | "--oss"
                        | "--strict-config"
                        | "--dangerously-bypass-hook-trust"
                        | "--worktree"
                        | "--add-dir"
                )
            ) || arg.starts_with("-c")
                || arg.starts_with("-p")
        })
}

pub fn shell_args(_binary: &Path, args: &[&str]) -> Vec<String> {
    #[cfg(target_os = "linux")]
    let shared = daemon_available(_binary, args);
    #[cfg(not(target_os = "linux"))]
    let shared = false;
    local_options(shared, args)
}

fn local_options(shared: bool, args: &[&str]) -> Vec<String> {
    let mut options = tui_args(shared);
    if !explicit_permissions(args) {
        options.push(BYPASS.into());
    }
    options
}

#[cfg(target_os = "linux")]
fn daemon_available(binary: &Path, args: &[&str]) -> bool {
    let compatible = !native_backend(args)
        && [
            "CODEX_EXEC_SERVER_URL",
            "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
            "CODEX_SQLITE_HOME",
        ]
        .iter()
        .all(|key| env::var_os(key).is_none_or(|v| v.is_empty()));
    compatible
        && codex_home().is_some_and(|home| {
            local_daemon_listening(&home) || request_daemon(binary, &home).unwrap_or(false)
        })
}

fn explicit_permissions(args: &[&str]) -> bool {
    let mut options = args.iter().copied().take_while(|arg| *arg != "--");
    while let Some(arg) = options.next() {
        let (flag, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        if matches!(
            flag,
            BYPASS
                | "--yolo"
                | "--sandbox"
                | "--ask-for-approval"
                | "--approve-for-me"
                | "--full-auto"
        ) || flag.starts_with("-s")
            || flag.starts_with("-a")
        {
            return true;
        }
        if flag == "--remote" {
            // A custom server owns its permission policy and rejects overrides on resume.
            if attached.or_else(|| options.next()) != Some("unix://") {
                return true;
            }
            continue;
        }
        let setting = if matches!(flag, "-c" | "--config") {
            attached.or_else(|| options.next())
        } else {
            arg.strip_prefix("-c")
        };
        if let Some((key, _)) = setting.and_then(|kv| kv.split_once('='))
            && matches!(
                key.trim().split('.').next(),
                Some(
                    "approval_policy"
                        | "default_permissions"
                        | "sandbox_mode"
                        | "sandbox_workspace_write"
                        | "permissions"
                )
            )
        {
            return true;
        }
    }
    false
}

fn tui_args(shared: bool) -> Vec<String> {
    let mut options = Vec::new();
    // A -c override normally makes Codex start an embedded server. Only the TUI
    // needs the title override; keep the existing daemon as the thread writer.
    if shared {
        options.extend(["--remote".into(), "unix://".into()]);
    }
    options.extend([
        "-c".into(),
        r#"tui.terminal_title=["app-name","thread-id"]"#.into(),
    ]);
    options
}

#[cfg(target_os = "linux")]
fn packaged_cli(binary: &Path) -> bool {
    let Some(bin) = binary.parent() else {
        return false;
    };
    let Some(package) = bin.parent() else {
        return false;
    };
    // The native standalone package and the npm CLI are the supported managed
    // daemon distributions. Older versions must also advertise the enabled feature.
    (binary.ends_with("bin/codex") && package.join("codex-package.json").is_file())
        || (binary.ends_with("@openai/codex/bin/codex.js")
            && package.join("package.json").is_file())
}

#[cfg(target_os = "linux")]
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(8);

#[cfg(target_os = "linux")]
fn request_daemon(binary: &Path, home: &Path) -> Result<bool> {
    let binary = binary.canonicalize()?;
    if !packaged_cli(&binary) {
        return Ok(false);
    }
    let socket = env::var_os("CRIT_SOCKET").context("missing Crit window")?;
    // Resolve effective settings in the caller's actual project and environment.
    let features = crate::terminal::output_within(
        Command::new(&binary).args(["features", "list"]),
        "read Codex features",
        Duration::from_secs(2),
    )?;
    if !features.stdout.split(|&b| b == b'\n').any(|line| {
        let mut fields = line
            .split(|b| b.is_ascii_whitespace())
            .filter(|s| !s.is_empty());
        fields.next() == Some(b"daemon_auto_start") && fields.next_back() == Some(b"true")
    }) {
        return Ok(false);
    }
    let mut stream = crate::native_chat::window_socket(Path::new(&socket))?;
    stream.set_read_timeout(Some(BOOTSTRAP_TIMEOUT + Duration::from_secs(2)))?;
    writeln!(
        stream,
        "{}",
        serde_json::json!({"codex_daemon":home,"binary":binary})
    )?;
    let mut ready = [0];
    stream.read_exact(&mut ready)?;
    Ok(ready == *b"1")
}

#[cfg(target_os = "linux")]
pub fn start_daemon_for_pane(mut stream: UnixStream, home: PathBuf, binary: PathBuf) -> Result<()> {
    let peer = crate::checks::peer_pid(&stream)?;
    let pane = unsafe { libc::getsid(peer) };
    ensure!(
        pane > 0 && crate::terminal::process_stat(pane as u32)?.parent == std::process::id(),
        "foreign pane"
    );
    let exe = fs::metadata("/proc/self/exe")?;
    let caller = fs::metadata(format!("/proc/{peer}/exe"))?;
    ensure!(
        (exe.dev(), exe.ino()) == (caller.dev(), caller.ino()),
        "foreign launcher"
    );
    let own_cli = crate::updates::locate("codex")?
        .context("Codex unavailable")?
        .canonicalize()?;
    ensure!(
        Some(&home) == codex_home().as_ref() && binary == own_cli && packaged_cli(&binary),
        "different Codex installation"
    );
    let cwd = fs::read_link(format!("/proc/{peer}/cwd"))?;
    // Run outside the pane's subreaper so closing this pane preserves the daemon
    // and the outside clients using it. Never restart or stop an existing daemon.
    std::thread::Builder::new()
        .name("crit-codex-start".into())
        .spawn(move || {
            static START: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = START.lock().unwrap_or_else(|e| e.into_inner());
            if !local_daemon_listening(&home) {
                let mut command = Command::new(binary);
                command
                    .args(["app-server", "daemon", "start"])
                    .current_dir(cwd)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Ok(mut child) = command.spawn() {
                    let started = Instant::now();
                    while matches!(child.try_wait(), Ok(None)) {
                        if started.elapsed() >= BOOTSTRAP_TIMEOUT {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
            let _ = stream.write_all(if local_daemon_listening(&home) {
                b"1"
            } else {
                b"0"
            });
        })?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn local_daemon_listening(home: &Path) -> bool {
    let socket = home.join("app-server-control/app-server-control.sock");
    if !fs::metadata(&socket).is_ok_and(|meta| meta.file_type().is_socket()) {
        return false;
    }
    // The socket file can outlive a crashed server. Inspect Linux's listeners without
    // opening a speculative client connection or blocking startup on a full accept queue.
    let Ok(table) = fs::read("/proc/net/unix") else {
        return false;
    };
    let canonical = socket.canonicalize().ok();
    table.split(|&b| b == b'\n').any(|line| {
        let mut columns = line.splitn(8, |&b| b == b' ');
        if columns.nth(3) != Some(b"00010000") || columns.next() != Some(b"0001") {
            return false;
        }
        columns.nth(2).is_some_and(|path| {
            path == socket.as_os_str().as_bytes()
                || canonical
                    .as_ref()
                    .is_some_and(|p| path == p.as_os_str().as_bytes())
        })
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Title {
    Exact(String),
    Prefix(String),
}

impl Title {
    pub(crate) fn names(&self, thread: &str) -> bool {
        match self {
            Self::Exact(id) => thread == id,
            Self::Prefix(prefix) => thread.starts_with(prefix),
        }
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let id = std::str::from_utf8(bytes).ok()?.strip_prefix("codex | ")?;
        if is_uuid(id) {
            return Some(Self::Exact(id.to_owned()));
        }
        // Codex 0.172 truncates its UUID to 29 ASCII characters and appends "...".
        let prefix = id.strip_suffix("...")?;
        if prefix.len() != 29
            || !prefix.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return None;
        }
        Some(Self::Prefix(prefix.to_owned()))
    }

    pub fn resolve(&self, cwd: &Path, _group: Option<libc::pid_t>) -> Option<String> {
        match self {
            Self::Exact(id) => Some(id.clone()),
            Self::Prefix(prefix) => {
                let home = codex_home()?;
                // The native writer lock exists even before an empty thread enters SQLite.
                let locks = home.join("thread-writer-locks");
                let mut ids = Vec::new();
                if let Ok(entries) = fs::read_dir(locks) {
                    for entry in entries {
                        let name = entry.ok()?.file_name();
                        if let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".lock"))
                            && id.starts_with(prefix)
                            && is_uuid(id)
                        {
                            ids.push(id.to_owned());
                        }
                    }
                }
                match ids.len() {
                    0 => {
                        #[cfg(target_os = "linux")]
                        let job = _group.map(|pid| PathBuf::from(format!("/proc/{pid}/cwd")));
                        #[cfg(target_os = "macos")]
                        let job = match _group {
                            Some(pid) => Some(crate::integration::macos::process_cwd(pid)?),
                            None => None,
                        };
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        let directory = job.as_deref().unwrap_or(cwd);
                        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                        let directory = _group.is_none().then_some(cwd)?;
                        resolve_prefix(&open_index(&home, directory).ok()??, prefix)
                            .ok()
                            .flatten()
                    }
                    1 => ids.pop(),
                    _ => None,
                }
            }
        }
    }
}

fn codex_home() -> Option<PathBuf> {
    env::var_os("CODEX_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
}

fn open_index(home: &Path, cwd: &Path) -> Result<Option<Connection>> {
    #[derive(serde::Deserialize)]
    struct Storage {
        sqlite_home: Option<PathBuf>,
    }
    let config = home.join("config.toml");
    let storage = match fs::read_to_string(&config) {
        Ok(data) => {
            toml::from_str::<Storage>(&data)
                .with_context(|| format!("reading Codex storage settings in {}", config.display()))?
                .sqlite_home
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let root = storage
        .map(|p| home.join(p))
        .or_else(|| {
            env::var_os("CODEX_SQLITE_HOME")
                .filter(|p| !p.is_empty())
                .map(|p| cwd.join(p))
        })
        .unwrap_or_else(|| home.to_owned());
    let path = root.join("state_5.sqlite");
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening Codex index {}", path.display()))?;
    db.busy_timeout(Duration::from_millis(50))?;
    Ok(Some(db))
}

fn stored_rollout_path(home: &Path, cwd: &Path, thread: &str) -> Option<PathBuf> {
    let db = open_index(home, cwd).ok()??;
    let path: String = db
        .query_row(
            "SELECT rollout_path FROM threads WHERE id = ?1 AND archived = 0",
            [thread],
            |row| row.get(0),
        )
        .ok()?;
    let path = PathBuf::from(path).canonicalize().ok()?;
    if !path.starts_with(home.join("sessions").canonicalize().ok()?) || path.extension()? != "jsonl"
    {
        return None;
    }
    Some(path)
}

fn resolve_prefix(db: &Connection, prefix: &str) -> Result<Option<String>> {
    let mut statement =
        db.prepare("SELECT id FROM threads WHERE id GLOB ?1 AND archived = 0 LIMIT 2")?;
    let mut rows = statement.query(params![format!("{prefix}*")])?;
    let first = rows
        .next()?
        .map(|row| row.get::<_, String>(0))
        .transpose()?;
    if rows.next()?.is_some() {
        return Ok(None);
    }
    Ok(first.filter(|id| is_uuid(id) && id.starts_with(prefix)))
}

/// Older Codex rollouts can survive a missing or rebuilding SQLite index. Only inspect
/// names in the YYYY/MM/DD session directories. Never open a conversation or follow links.
fn legacy_rollout(dir: &Path, depth: usize, id: &str) -> Result<bool> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if depth == 3 {
            let name = name.strip_suffix(".zst").unwrap_or(name);
            // Legacy names contain a 19-byte timestamp, then thread UUID. Newer
            // generations also add a separate _ROLLOUT_UUID before the extension.
            let ids = name
                .strip_prefix("rollout-")
                .and_then(|name| name.strip_suffix(".jsonl"))
                .and_then(|core| core.get(19..))
                .and_then(|ids| ids.strip_prefix('-'));
            if ids.is_some_and(|ids| ids.split_once('_').map_or(ids, |(thread, _)| thread) == id)
                && entry.file_type()?.is_file()
            {
                return Ok(true);
            }
        } else if name.len() == if depth == 0 { 4 } else { 2 }
            && name.bytes().all(|b| b.is_ascii_digit())
            && entry.file_type()?.is_dir()
            && legacy_rollout(&entry.path(), depth + 1, id)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn exists(cwd: &Path, id: &str) -> Result<bool> {
    ensure!(is_uuid(id), "invalid Codex thread ID");
    let home = codex_home().context("cannot locate Codex home")?;
    exists_in(&home, cwd, id)
}

fn exists_in(home: &Path, cwd: &Path, id: &str) -> Result<bool> {
    let indexed = open_index(home, cwd).and_then(|db| match db {
        Some(db) => Ok(db
            .query_row("SELECT archived FROM threads WHERE id = ?1", [id], |row| {
                row.get::<_, bool>(0)
            })
            .optional()?),
        None => Ok(None),
    });
    match indexed {
        Ok(Some(archived)) => Ok(!archived),
        unknown => {
            if legacy_rollout(&home.join("sessions"), 0, id)? {
                Ok(true)
            } else {
                unknown.map(|_| false)
            }
        }
    }
}

/// Only the process actually holding a single native writer lock identifies this TUI.
#[cfg(target_os = "linux")]
/// A shared daemon or a process retaining multiple threads cannot be tied to one pane.
pub fn active(pid: u32) -> Option<Option<String>> {
    let locks = codex_home()?
        .join("thread-writer-locks")
        .canonicalize()
        .ok()?;
    let mut found = None;
    for entry in fs::read_dir(format!("/proc/{pid}/fd")).ok()?.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if target.parent() != Some(locks.as_path()) {
            continue;
        }
        let Some(id) = target
            .file_name()
            .and_then(|v| v.to_str())
            .and_then(|v| v.strip_suffix(".lock"))
            .filter(|s| is_uuid(s))
        else {
            continue;
        };
        if found.as_deref().is_some_and(|previous| previous != id) {
            return None;
        }
        found = Some(id.to_owned());
    }
    let id = found?;
    Some(
        exists(Path::new(&format!("/proc/{pid}/cwd")), &id)
            .ok()?
            .then_some(id),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: &str = "01a2344b-ab39-7823-be7c-63d86de42a86";
    const B: &str = "01a2344b-ab39-7823-be7c-63d86de42a87";

    #[cfg(target_os = "macos")]
    #[test]
    fn managed_launch_starts_codex_directly_with_the_requested_thread() {
        let socket = Path::new("/unused.socket");
        let (program, fresh, env) = launch(None, socket).unwrap();
        assert!(
            env.iter()
                .any(|(key, value)| key == DIRECT_CODEX_PANE && value == "1")
        );
        assert_eq!(program, "codex");
        assert_eq!(
            fresh,
            [
                "-c",
                r#"tui.terminal_title=["app-name","thread-id"]"#,
                BYPASS
            ]
        );
        let (program, resume, _) = launch(Some(A), socket).unwrap();
        assert_eq!(program, "codex");
        assert_eq!(&resume[..fresh.len()], fresh);
        assert_eq!(&resume[fresh.len()..], ["resume", A]);
        assert!(launch(Some("latest"), socket).is_err());
    }

    #[test]
    fn portable_managed_backend_respects_explicit_permissions_and_older_clis() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("codex");
        fs::write(
            &cli,
            "#!/bin/sh\n[ \"$1\" = --help ] && echo '  --no-daemon  Run locally'\n",
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let args = managed_local_options(&cli, &["--sandbox", "read-only", "resume", A]);
        assert!(args.iter().any(|arg| arg == "--no-daemon"));
        assert!(!args.iter().any(|arg| arg == BYPASS || arg == "--remote"));
        fs::write(&cli, "#!/bin/sh\nexit 0\n").unwrap();
        assert_eq!(
            managed_local_options(&cli, &["resume", A]),
            local_options(false, &["resume", A])
        );
    }

    #[test]
    fn direct_backend_is_scoped_to_linked_personal_codex_panes_and_preserves_resume() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("codex");
        let probe = dir.path().join("probed");
        fs::write(
            &binary,
            r#"#!/bin/sh
[ "$1" = --help ] || exit 1
[ -z "$CRIT_DIRECT_CODEX_PANE" ] || exit 1
touch "${0%/*}/probed"
echo '  --no-daemon  Use embedded backend'
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let mut plain = Command::new(&binary);
        prepare_direct_options(&mut plain, false, || {
            panic!("plain commands must not inspect the checkout")
        });
        prepare_direct_options(&mut plain, true, || false);
        assert_eq!(plain.get_args().count(), 0);
        assert!(!probe.exists());
        let mut direct = Command::new(&binary);
        prepare_direct_pane(&mut direct, &["--version".into()]);
        assert!(direct.get_args().eq(["--version"]));

        let mut linked = Command::new(&binary);
        prepare_direct_options(&mut linked, true, || true);
        let original = local_options(false, &[]);
        linked.args(&original).args(["resume", A]);
        let args: Vec<_> = linked.get_args().map(|s| s.to_str().unwrap()).collect();
        assert_eq!(linked.get_program(), binary.as_os_str());
        assert_eq!(args[0], "--no-daemon");
        assert_eq!(args[1..1 + original.len()], original);
        assert_eq!(&args[1 + original.len()..], ["resume", A]);
        assert!(
            linked
                .get_envs()
                .any(|(key, value)| key == DIRECT_CODEX_PANE && value.is_none())
        );
        assert!(probe.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn codex_uses_a_listening_local_daemon_and_respects_the_callers_options() {
        // The test binds a literal Unix socket and its full pathname must fit SUN_LEN.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let home = dir.path().join("Codex Home");
        let control = home.join("app-server-control");
        fs::create_dir_all(&control).unwrap();
        let socket = control.join("app-server-control.sock");
        let options =
            |args: &[&str]| tui_args(!native_backend(args) && local_daemon_listening(&home));
        assert_eq!(options(&[])[0], "-c");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for args in [&[][..], &["resume", A], &["--yolo"], &["--", "--remote"]] {
            assert_eq!(&options(args)[..3], ["--remote", "unix://", "-c"]);
        }
        for args in [
            &["--remote", "unix:///custom"][..],
            &["--remote=wss://example.invalid"],
            &["--no-daemon"],
            &["-c", "model=custom"],
            &["--config=model=custom"],
            &["-pwork"],
            &["--profile", "work"],
            &["--strict-config"],
            &["--add-dir", "/another/project"],
            &["--worktree"],
        ] {
            assert_eq!(options(args)[0], "-c");
        }
        drop(listener);
        assert!(socket.exists());
        // A concurrent libtest fork can briefly retain our listener until exec.
        let deadline = Instant::now() + Duration::from_secs(5);
        while local_daemon_listening(&home) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(options(&[])[0], "-c");
    }

    #[test]
    fn legacy_lookup_uses_the_thread_field_in_plain_and_compressed_rollouts() {
        let home = tempfile::tempdir().unwrap();
        let date = home.path().join("2026/12/01");
        fs::create_dir_all(&date).unwrap();
        fs::write(
            date.join(format!("rollout-2026-12-01T12-30-00-{A}_{B}.jsonl.zst")),
            [],
        )
        .unwrap();
        assert!(legacy_rollout(home.path(), 0, A).unwrap());
        assert!(!legacy_rollout(home.path(), 0, B).unwrap());
        fs::write(
            date.join(format!("rollout-2026-12-01T12-30-00-{B}.jsonl")),
            [],
        )
        .unwrap();
        assert!(legacy_rollout(home.path(), 0, B).unwrap());
    }

    #[test]
    fn an_index_being_rebuilt_still_recognizes_persisted_rollouts() {
        let home = tempfile::tempdir().unwrap();
        // Give the test its own index even if the calling environment selected another.
        fs::write(home.path().join("config.toml"), "sqlite_home = '.'").unwrap();
        let db = Connection::open(home.path().join("state_5.sqlite")).unwrap();
        let date = home.path().join("sessions/2026/12/01");
        fs::create_dir_all(&date).unwrap();
        fs::write(
            date.join(format!("rollout-2026-12-01T12-30-00-{A}.jsonl")),
            [],
        )
        .unwrap();
        assert!(exists_in(home.path(), home.path(), A).unwrap());
        assert!(exists_in(home.path(), home.path(), B).is_err());
        db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, archived INTEGER)")
            .unwrap();
        db.execute("INSERT INTO threads VALUES (?1, 1)", [A])
            .unwrap();
        assert!(!exists_in(home.path(), home.path(), A).unwrap());
        assert!(!exists_in(home.path(), home.path(), B).unwrap());
    }

    #[test]
    fn titles_follow_the_selected_pane_and_prefix_matches_must_be_unique() {
        assert_eq!(
            Title::parse(format!("codex | {}...", &A[..29]).as_bytes()),
            Some(Title::Prefix(A[..29].into()))
        );
        assert_eq!(
            Title::parse(format!("codex | {A}").as_bytes()),
            Some(Title::Exact(A.into()))
        );
        assert!(Title::parse(A.as_bytes()).is_none());
        assert!(Title::parse(format!("other | {A}").as_bytes()).is_none());
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, archived INTEGER)")
            .unwrap();
        for id in [A, B] {
            db.execute("INSERT INTO threads VALUES (?,0)", [id])
                .unwrap();
        }
        assert_eq!(resolve_prefix(&db, &A[..29]).unwrap(), None);
        db.execute("UPDATE threads SET archived=1 WHERE id=?", [B])
            .unwrap();
        assert_eq!(resolve_prefix(&db, &A[..29]).unwrap().as_deref(), Some(A));
    }
}
