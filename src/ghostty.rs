use crate::event::Event;
use anyhow::{Context, Result};
mod colors;
pub(crate) use colors::{ColorInput, cached_colors, request_colors};
use std::{
    env,
    ffi::CStr,
    io::Write,
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    time::Duration,
};

const TABLE: &[u8] = include_bytes!("../integrations/ghostty.conf");
const SCRIPT: &str = include_str!("../integrations/ghostty-routing.js");

pub(crate) struct Surface {
    tty: String,
    controller: Mutex<Option<Controller>>,
}

impl Surface {
    pub fn current() -> Option<Self> {
        if !is_outer_terminal()
            || env::var_os("SSH_TTY").is_some()
            || env::var_os("SSH_CONNECTION").is_some()
        {
            return None;
        }
        let mut buf = [0; 1024];
        if unsafe { libc::ttyname_r(libc::STDOUT_FILENO, buf.as_mut_ptr(), buf.len()) } != 0 {
            return None;
        }
        let tty = unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_str()
            .ok()?
            .to_owned();
        Some(Self {
            tty,
            controller: Mutex::new(None),
        })
    }

    pub fn route(&self, active: bool, events: &SyncSender<Event>) -> Result<()> {
        let mut controller = self.controller.lock().unwrap_or_else(|e| e.into_inner());
        if controller
            .as_ref()
            .is_some_and(|c| !matches!(c.finished.try_recv(), Err(mpsc::TryRecvError::Empty)))
        {
            *controller = None;
        }
        if controller.is_none() {
            if !active {
                return Ok(());
            }
            let mut command = Command::new("/usr/bin/osascript");
            command.process_group(0);
            command
                .args(["-l", "JavaScript", "-e", SCRIPT, &self.tty])
                .arg(env::var_os("GHOSTTY_SURFACE_ID").unwrap_or_default());
            *controller = Some(Controller::start(command, events.clone())?);
        }
        controller.as_mut().unwrap().set_active(active)
    }

    pub fn leave(&self) {
        if let Some(controller) = self
            .controller
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            controller.release();
        }
    }
}

struct Controller {
    input: UnixStream,
    finished: Receiver<()>,
}

impl Controller {
    fn start(mut command: Command, events: SyncSender<Event>) -> Result<Self> {
        let (input, commands) = UnixStream::pair()?;
        input.set_nonblocking(true)?;
        let (done, finished) = mpsc::channel();
        // Apple Events can wait on the system's Automation permission dialog. Keep
        // the window responsive while Ghostty processes the requested modes in order.
        std::thread::Builder::new()
            .name("ghostty-shortcuts".into())
            .spawn(move || {
                let result = command
                    .stdin(OwnedFd::from(commands))
                    .stdout(Stdio::null())
                    .output()
                    .context("Running Ghostty shortcut controller")
                    .and_then(|output| {
                        anyhow::ensure!(
                            output.status.success(),
                            "Ghostty shortcuts: {}",
                            String::from_utf8_lossy(&output.stderr).trim()
                        );
                        Ok(())
                    });
                let _ = done.send(());
                if let Err(error) = result {
                    let _ = events.send(Event::Error(format!("{error:#}")));
                }
            })?;
        Ok(Self { input, finished })
    }

    fn set_active(&mut self, active: bool) -> Result<()> {
        self.input
            .write_all(if active { b"+" } else { b"-" })
            .context("Switching Ghostty shortcuts")?;
        Ok(())
    }

    fn release(self) {
        drop(self.input);
        // Normally the previous table is restored before the shell redraws. EOF
        // also guarantees release after a delayed Apple Event or a killed Crit.
        let _ = self.finished.recv_timeout(Duration::from_millis(250));
    }
}

/// Terminal color reports can travel over SSH. Apple Events can only address a local surface.
pub(crate) fn is_outer_terminal() -> bool {
    let term = env::var("TERM").unwrap_or_default();
    (term == "xterm-ghostty"
        || env::var("TERM_PROGRAM").is_ok_and(|p| p.eq_ignore_ascii_case("ghostty")))
        && !term.starts_with("tmux")
        && !term.starts_with("screen")
        && env::var_os("TMUX").is_none()
        && env::var_os("STY").is_none()
        && env::var_os("CRIT_SESSION").is_none()
}

pub fn install() -> Result<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME").context("HOME is unset")?);
    let mac = home.join("Library/Application Support/com.mitchellh.ghostty");
    let xdg = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
        .join("ghostty");
    let names = ["config.ghostty", "config"];
    let (dir, name) = [&mac, &xdg]
        .into_iter()
        .find_map(|dir| {
            names
                .into_iter()
                .find(|name| dir.join(name).is_file())
                .map(|name| (dir.as_path(), name))
        })
        .unwrap_or((mac.as_path(), names[0]));
    install_in(dir, name)
}

fn install_in(dir: &Path, name: &str) -> Result<PathBuf> {
    crate::kitty::install_include(dir, name, TABLE, b"config-file = crit.conf", |config| {
        config.split(|b| *b == b'\n').any(|line| {
            let Some(pos) = line.iter().position(|b| *b == b'=') else {
                return false;
            };
            line[..pos].trim_ascii() == b"config-file"
                && matches!(
                    line[pos + 1..].trim_ascii(),
                    b"crit.conf" | b"./crit.conf" | b"\"crit.conf\"" | b"\"./crit.conf\""
                )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn setup_preserves_user_config_and_adds_only_named_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.ghostty");
        fs::write(&config, "keybind = super+t=new_tab").unwrap();
        install_in(dir.path(), "config.ghostty").unwrap();
        install_in(dir.path(), "config.ghostty").unwrap();
        assert_eq!(
            fs::read_to_string(config).unwrap(),
            "keybind = super+t=new_tab\nconfig-file = crit.conf\n"
        );
        let table = fs::read_to_string(dir.path().join("crit.conf")).unwrap();
        assert!(
            table
                .lines()
                .filter(|line| line.starts_with("keybind"))
                .all(|line| line.starts_with("keybind = crit/"))
        );
        for key in ["super+t", "ctrl+shift+t"] {
            assert!(
                table
                    .lines()
                    .any(|line| line == format!("keybind = crit/{key}=csi:116;6u"))
            );
        }
    }

    // Exercise the deployed JXA and its real pipe handshake. Only the GUI object
    // is substituted, so this can run without commandeering a developer's tab.
    #[test]
    fn ghostty_controller_releases_only_its_surface_on_eof() {
        const FIXTURE: &str = r#"
function run() {
    const surface = {exists: () => true, tty: () => "/dev/test", id: () => "test-id"};
    const stale = {exists: () => true, tty: () => "/dev/other", id: () => "stale"};
    const stack = ["original"];
    const changes = [];
    const app = {
        running: () => true,
        terminals: {
            whose: query => query.tty === "/dev/test" ? [surface] : [],
            byId: id => id === "stale" ? stale : surface
        },
        performAction: (action, options) => {
            if (options.on !== surface) throw Error("wrong target");
            changes.push(action);
            if (action === "activate_key_table:crit") stack.push("crit");
            else if (action === "deactivate_key_table" && stack.pop() === "crit") {}
            else throw Error("unexpected action " + action);
            return true;
        }
    };
    holdShortcuts(app, "/dev/test", "stale");
    if (stack.join() !== "original") throw Error("original bindings not restored");
    const pair = ["activate_key_table:crit", "deactivate_key_table"];
    if (changes.join() !== pair.concat(pair).join()) throw Error("unexpected transitions " + changes);
}"#;
        let script = format!("{SCRIPT}\n{FIXTURE}");
        let mut command = Command::new("/usr/bin/osascript");
        command.args(["-l", "JavaScript", "-e", &script]);
        let (tx, events) = mpsc::sync_channel(1);
        let mut controller = Controller::start(command, tx).unwrap();
        for mode in [true, true, false, true] {
            controller.set_active(mode).unwrap();
        }
        controller.release();
        match events.recv_timeout(Duration::from_secs(5)) {
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
            Ok(Event::Error(message)) => panic!("{message}"),
            _ => panic!("Ghostty controller did not finish"),
        }
    }

    #[test]
    fn waiting_for_automation_does_not_block_shortcuts_or_terminal_restoration() {
        let dir = tempfile::tempdir().unwrap();
        let wait = dir.path().join("allow");
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "while [ ! -e \"$1\" ]; do /bin/sleep 0.05; done; /bin/cat >/dev/null",
                "test",
            ])
            .arg(&wait);
        let (tx, events) = mpsc::sync_channel(1);
        let mut controller = Controller::start(command, tx).unwrap();
        controller.set_active(true).unwrap();
        controller.set_active(false).unwrap();
        controller.release();
        fs::write(wait, []).unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }
}
