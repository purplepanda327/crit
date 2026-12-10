//! One stoppable Codex app-server per linked pane. Only terminal frames cross the Crit link.

use std::{
    env, fs,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub(crate) const SOCKET_ENV: &str = "CRIT_CODEX_VIEW_SOCKET";

pub(crate) fn directory() -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("crit-codex-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
}

pub(crate) fn socket(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("app.sock")
}

pub(crate) fn listening(path: &Path) -> bool {
    // Codex can publish a rendezvous symlink into its per-user Unix socket directory.
    fs::metadata(path).is_ok_and(|s| s.file_type().is_socket())
}

pub(crate) fn client_options(socket: &Path) -> Vec<String> {
    let mut options = vec![
        "--remote".to_owned(),
        format!("unix://{}", socket.display()),
    ];
    options.extend(super::tui_args(false));
    options
}

/// The stock TUI accepts an explicit resume only after Codex has saved the first turn.
/// The private backend can already hold an empty thread with a title and a writer lock.
pub(crate) fn can_resume(cwd: &Path, id: &str) -> bool {
    super::codex_home()
        .and_then(|home| super::stored_rollout_path(&home, cwd, id))
        .is_some_and(|path| path.is_file())
}

pub(crate) fn start(binary: &Path, args: &[&str]) -> Option<PathBuf> {
    let path = PathBuf::from(env::var_os(SOCKET_ENV)?);
    // Dedicated panes are fresh chats or exact resumes, optionally with a handoff prompt.
    // Explicit backend, model and policy flags retain their original launch semantics.
    if !matches!(args, [] | ["resume", _] | ["resume", _, _])
        || args
            .get(1)
            .is_some_and(|id| !crate::native_chat::is_uuid(id))
        || args.get(2).is_some_and(|prompt| prompt.starts_with('-'))
    {
        return None;
    }
    if !super::supports_option(binary, b"--remote") {
        return None;
    }
    let help = crate::terminal::output_within(
        Command::new(binary)
            .args(["app-server", "--help"])
            .env_remove(SOCKET_ENV)
            .env_remove(super::DIRECT_CODEX_PANE),
        "check Codex native viewport support",
        Duration::from_secs(2),
    )
    .ok()?;
    if !String::from_utf8_lossy(&help.stdout).contains("unix://PATH") {
        return None;
    }
    // Keep the writer under the same supervisor as its owning TUI, including on handoff.
    // A nested supervisor also reaps a CLI wrapper and its children on failed startup.
    let mut backend = Command::new(crate::platform::running_executable().ok()?);
    backend
        .args(["__pane", "--parent", &std::process::id().to_string(), "--"])
        .arg(binary)
        .args(["app-server", "--listen"])
        .arg(format!("unix://{}", path.display()))
        // These are the existing dedicated pane's BYPASS settings. Custom arguments above
        // keep the ordinary launcher, and Codex still applies its managed requirements.
        .args([
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "sandbox_mode=\"danger-full-access\"",
        ])
        .env_remove(SOCKET_ENV)
        .env_remove(super::DIRECT_CODEX_PANE)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = backend.spawn().ok()?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while matches!(child.try_wait(), Ok(None)) {
        if listening(&path) {
            return Some(path);
        }
        if Instant::now() >= deadline {
            // TERM allows the supervisor to finish its descendant cleanup.
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::remove_file(path);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{fs::symlink, net::UnixListener};

    #[test]
    fn the_pane_socket_is_private_and_accepts_codex_rendezvous_links() {
        let dir = directory().unwrap();
        assert_eq!(
            fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let path = socket(&dir);
        assert!(!listening(&path));
        let target = dir.path().join("listener");
        symlink(&target, &path).unwrap();
        assert!(!listening(&path));
        let _listener = UnixListener::bind(target).unwrap();
        assert!(listening(&path));
    }
}
