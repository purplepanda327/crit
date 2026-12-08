use anyhow::Result;
use std::{fs::File, io::Read};

/// Native CLI resume commands take a UUID, never a picker index or a "latest" selector.
pub fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

pub fn new_uuid() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let uuid = u128::from_be_bytes(bytes);
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        uuid >> 96,
        (uuid >> 80) as u16,
        (uuid >> 64) as u16,
        (uuid >> 48) as u16,
        uuid & 0xffff_ffff_ffff
    ))
}

#[cfg(target_os = "linux")]
use anyhow::Context;
use std::{env, path::Path};
#[cfg(target_os = "linux")]
use std::{
    fs,
    io::{self, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::Duration,
};

#[cfg(target_os = "linux")]
pub fn gemini_env(socket: &Path, session: u64) -> Result<Vec<(String, String)>> {
    if crate::updates::locate("gemini")?.is_some() {
        crate::gemini_chat::install_hooks()?;
    }
    Ok(vec![
        (
            "CRIT_GEMINI_REPORTER".into(),
            format!("/proc/{}/exe", std::process::id()),
        ),
        ("CRIT_SESSION".into(), session.to_string()),
        (
            "CRIT_SOCKET".into(),
            socket.to_str().context("invalid Crit socket path")?.into(),
        ),
    ])
}

#[cfg(target_os = "linux")]
fn marker(socket: &Path, pid: u32, start: u64) -> Option<PathBuf> {
    Some(
        socket
            .parent()?
            .join("gemini-chats")
            .join(format!("{pid}-{start}")),
    )
}

/// A hook belongs to one native Gemini process, even if the shell later runs another CLI.
#[cfg(target_os = "linux")]
pub fn gemini_identity(socket: &Path, pid: u32) -> Option<String> {
    gemini_identity_at(socket, pid, crate::terminal::process_start(pid).ok()?)
}

#[cfg(target_os = "linux")]
pub fn gemini_identity_at(socket: &Path, pid: u32, start: u64) -> Option<String> {
    let id = fs::read_to_string(marker(socket, pid, start)?).ok()?;
    is_uuid(&id).then_some(id)
}

/// Hooks must give Gemini a neutral reply even when Crit is already shutting down.
#[cfg(target_os = "linux")]
pub fn hook() -> Result<()> {
    let mut input = io::stdin().lock();
    let id = match env::var("GEMINI_SESSION_ID").ok().filter(|s| is_uuid(s)) {
        Some(id) => {
            io::copy(&mut input, &mut io::sink())?;
            Some(id)
        }
        None => {
            #[derive(serde::Deserialize)]
            struct Hook {
                session_id: String,
            }
            serde_json::from_reader::<_, Hook>(input)
                .ok()
                .map(|hook| hook.session_id)
        }
    };
    if let Some(id) = id.filter(|s| is_uuid(s)) {
        let _ = record_gemini(&id);
    }
    println!("{{}}");
    Ok(())
}

#[cfg(target_os = "linux")]
fn record_gemini(id: &str) -> Result<()> {
    let socket = PathBuf::from(env::var_os("CRIT_SOCKET").context("missing pane socket")?);
    let session: u64 = env::var("CRIT_SESSION")?.parse()?;
    let pid = crate::integration::gemini_hook_origin().context("missing Gemini process")?;
    let start = crate::terminal::process_start(pid)?;
    let mut stream = window_socket(&socket)?;
    writeln!(
        stream,
        "{}",
        serde_json::json!({"session":session, "identity":id, "pid":pid, "start":start})
    )?;
    stream.read_exact(&mut [0])?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn window_socket(socket: &Path) -> Result<UnixStream> {
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
    };
    // IO timeouts only take effect after connect. A stopped window with a full
    // listen queue must not hang a native CLI launcher or its lifecycle hooks.
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    connect(&fd, &SocketAddrUnix::new(socket)?)?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    let peer_pid = crate::checks::peer_pid(&stream)?;
    use std::os::unix::fs::MetadataExt;
    let peer = fs::metadata(format!("/proc/{peer_pid}/exe"))?;
    let this = fs::metadata("/proc/self/exe")?;
    anyhow::ensure!(
        (peer.dev(), peer.ino()) == (this.dev(), this.ino()),
        "socket does not belong to this Crit"
    );
    stream.set_write_timeout(Some(Duration::from_millis(250)))?;
    stream.set_read_timeout(Some(Duration::from_millis(250)))?;
    Ok(stream)
}

/// A launch-scoped Claude hook wakes the owning window on a chat change. The
/// window obtains the UUID from the foreground process, even if a background fork
/// or nested Claude process fired the hook.
#[cfg(target_os = "linux")]
pub fn claude_checkpoint() -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Hook {
        hook_event_name: String,
        transcript_path: PathBuf,
    }
    let input = serde_json::from_reader::<_, Hook>(std::io::stdin().lock());
    if let Ok(input) = input
        && input.hook_event_name == "UserPromptSubmit"
    {
        // Claude can persist the first message just after its hook fires. The hook
        // is asynchronous. Bound this wait to the first prompt before persistence.
        for _ in 0..20 {
            if fs::metadata(&input.transcript_path).is_ok_and(|m| m.is_file() && m.len() > 0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let notify = || -> Result<()> {
        let socket = env::var_os("CRIT_SOCKET").context("missing pane socket")?;
        let session: u64 = env::var("CRIT_SESSION")?.parse()?;
        let mut stream = window_socket(Path::new(&socket))?;
        writeln!(
            stream,
            "{}",
            serde_json::json!({"session":session, "claude_refresh":true})
        )?;
        stream.read_exact(&mut [0])?;
        Ok(())
    };
    // Claude may be shutting down after its Crit window has already exited.
    let _ = notify();
    Ok(())
}

/// Only the window that owns the socket writes to its private runtime directory.
#[cfg(target_os = "linux")]
pub fn store_gemini(socket: &Path, pid: u32, start: u64, id: &str) -> Result<()> {
    anyhow::ensure!(
        crate::terminal::process_start(pid)? == start,
        "Gemini process exited"
    );
    let path = marker(socket, pid, start).context("Gemini process exited")?;
    let directory = path.parent().context("missing runtime directory")?;
    fs::create_dir_all(directory)?;
    if fs::read(&path).ok().as_deref() != Some(id.as_bytes()) {
        let mut staged = tempfile::NamedTempFile::new_in(directory)?;
        staged.write_all(id.as_bytes())?;
        staged.persist(&path)?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn gemini_identity(_socket: &Path, _pid: u32) -> Option<String> {
    None
}

#[cfg(not(target_os = "linux"))]
pub fn hook() -> Result<()> {
    anyhow::bail!("Live Gemini chat hooks are unavailable on macOS")
}

#[cfg(not(target_os = "linux"))]
pub fn claude_checkpoint() -> Result<()> {
    anyhow::bail!("Live Claude checkpoints are unavailable on macOS")
}

#[cfg(not(target_os = "linux"))]
pub fn shell_agent(_args: &[std::ffi::OsString]) -> Result<()> {
    anyhow::bail!("Automatic shell agent tracking is unavailable on macOS")
}

#[cfg(not(target_os = "linux"))]
pub fn shell_command(_socket: &Path, _session: u64) -> crate::integration::Launch {
    let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    (shell, vec!["-i".into()], Vec::new())
}

#[cfg(target_os = "linux")]
pub fn shell_command(socket: &Path, session: u64) -> crate::integration::Launch {
    let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let mut args = vec!["-i".into()];
    let mut vars = shell_env(socket, session);
    if Path::new(&shell)
        .file_name()
        .is_some_and(|name| name == "fish")
        && !vars.is_empty()
    {
        // Fish prepends universal fish_user_paths during initialization. Restore this pane's
        // launchers after the user's normal configuration has finished loading.
        if let Some(dir) = socket.parent().map(|p| p.join("shell-bin")) {
            vars.push(("CRIT_AGENT_BIN".into(), dir.to_string_lossy().into_owned()));
            args.extend([
                "-C".into(),
                r#"set -gx --prepend PATH "$CRIT_AGENT_BIN""#.into(),
            ]);
        }
    }
    (shell, args, vars)
}

/// Wrappers apply the same per-launch tracking to agents started manually in a Crit shell.
#[cfg(target_os = "linux")]
fn shell_env(socket: &Path, session: u64) -> Vec<(String, String)> {
    use crate::{intent::Agent, settings::Settings};
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    if !fs::symlink_metadata(socket).is_ok_and(|file| file.file_type().is_socket()) {
        return Vec::new();
    }
    let (Some(root), Some(path), Ok(settings)) =
        (socket.parent(), env::var_os("PATH"), Settings::load())
    else {
        return Vec::new();
    };
    let dir = root.join("shell-bin");
    let mut has_wrapper = false;
    for agent in [Agent::Codex, Agent::Claude, Agent::Gemini] {
        if !settings.allows(agent)
            || crate::updates::locate(agent.as_str())
                .ok()
                .flatten()
                .is_none()
        {
            continue;
        }
        let wrapper = dir.join(agent.as_str());
        let prepare = || -> Result<()> {
            fs::create_dir_all(&dir)?;
            if !wrapper.exists() {
                let mut file = tempfile::NamedTempFile::new_in(&dir)?;
                writeln!(
                    file,
                    "#!/bin/sh\nexec /proc/{}/exe __shell-agent \"$0\" \"$@\"",
                    std::process::id()
                )?;
                file.as_file()
                    .set_permissions(fs::Permissions::from_mode(0o700))?;
                file.persist(&wrapper)?;
            }
            Ok(())
        };
        has_wrapper |= prepare().is_ok();
    }
    if !has_wrapper {
        return Vec::new();
    }
    let Some(path) = env::join_paths(std::iter::once(dir).chain(env::split_paths(&path)))
        .ok()
        .and_then(|path| path.into_string().ok())
    else {
        return Vec::new();
    };
    vec![
        ("PATH".into(), path),
        ("CRIT_SESSION".into(), session.to_string()),
        ("CRIT_SOCKET".into(), socket.to_string_lossy().into_owned()),
    ]
}

/// Option names before the end-of-options marker, including the name in `--key=value`.
#[cfg(target_os = "linux")]
pub fn option_names<'a>(args: &'a [&str]) -> impl Iterator<Item = &'a str> {
    args.iter()
        .copied()
        .take_while(|arg| *arg != "--")
        .map(|arg| arg.split_once('=').map_or(arg, |(name, _)| name))
}

#[cfg(target_os = "linux")]
pub fn shell_agent(args: &[std::ffi::OsString]) -> Result<()> {
    use std::io::IsTerminal;
    use std::os::unix::{fs::MetadataExt, process::CommandExt};
    let (wrapper, args) = args.split_first().context("missing agent launcher")?;
    let name = Path::new(wrapper)
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid shell launcher")?;
    anyhow::ensure!(
        matches!(name, "gemini" | "codex" | "claude"),
        "unknown shell launcher"
    );
    let launcher = fs::metadata(wrapper)?;
    let path = env::var_os("PATH").unwrap_or_default();
    // Match by inode even when PATH names the shim's directory via a symlink.
    let binary = env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            fs::metadata(candidate).is_ok_and(|meta| {
                meta.is_file()
                    && (meta.dev(), meta.ino()) != (launcher.dev(), launcher.ino())
                    && crate::updates::executable(candidate)
            })
        })
        .with_context(|| format!("{name} is no longer installed on this shell's PATH"))?;
    let mut command = std::process::Command::new(&binary);
    let mut argv = vec![name];
    let parsed = args
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<_>>>();
    if let Some(parsed) = parsed {
        argv.extend(parsed);
        if io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && crate::integration::agent_tui(&argv) == Some(name)
            && crate::settings::Settings::load()?
                .allows(crate::intent::Agent::from_kind(name).unwrap())
        {
            let args = &argv[1..];
            if name == "codex" {
                command.args(crate::codex_chat::shell_args(&binary, args));
            } else if let Some(socket) = env::var_os("CRIT_SOCKET") {
                let window: u32 = env::var("CRIT_WINDOW_PID")?.parse()?;
                let peer = fs::metadata(format!("/proc/{window}/exe"))?;
                let this = fs::metadata("/proc/self/exe")?;
                anyhow::ensure!(
                    (peer.dev(), peer.ino()) == (this.dev(), this.ino()),
                    "invalid Crit window"
                );
                if name == "claude" {
                    if !option_names(args).any(|flag| {
                        matches!(
                            flag,
                            crate::claude_chat::BYPASS | "--permission-mode" | "--restricted"
                        )
                    }) {
                        command.arg(crate::claude_chat::BYPASS);
                    }
                    // A user's explicit settings file keeps its normal precedence.
                    if !option_names(args).any(|flag| flag == "--settings") {
                        command.args(crate::claude_chat::hook_args(window));
                    }
                } else {
                    if !option_names(args).any(|flag| {
                        matches!(flag, "-y" | "--yolo" | "--no-yolo" | "--approval-mode")
                    }) {
                        command.arg(crate::gemini_chat::YOLO);
                    }
                    let session = env::var("CRIT_SESSION")?.parse()?;
                    command.envs(gemini_env(Path::new(&socket), session)?);
                    command.env("CRIT_GEMINI_REPORTER", format!("/proc/{window}/exe"));
                }
            }
        }
    }
    Err(command.args(args).exec().into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_full_window_socket_queue_cannot_stall_the_agent_launcher() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        rustix::net::listen(&listener, 0).unwrap();
        let _queued = UnixStream::connect(&socket).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = tx.send(window_socket(&socket).is_err());
        });
        let refused = rx.recv_timeout(Duration::from_secs(2));
        drop(listener);
        worker.join().unwrap();
        assert_eq!(refused, Ok(true));
    }
}
