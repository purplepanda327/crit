mod rex;
mod viewer;

use crate::outer_keys::OuterKeys;
use crate::restore;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(crate) const HELP: &str = "crit attach [--fresh] [--repo PATH] [--agent NAME]
  Open a persistent Crit workspace or reconnect to the running one, even one
  that is already on screen. Plain crit does the same for one that is not.
  Uses a running local Rex server with Rex Rune in a graphical login, or tmux in a terminal.
  Startup options apply when creating the workspace.
  tmux gives this workspace one screen sized to the widest and tallest attached terminals.
  Smaller terminals show the area around the cursor. For a chat that fits each device,
  open Crit on each paired personal device and select the chat in its top row.
  Close the window to disconnect, or press F10 then D to get the shell back.
  F10 then Y exits Crit and saves its workspace.
crit detach
  Disconnect clients from this profile's persistent workspace and keep its panes running.";

fn tmux(label: &str) -> Command {
    let mut cmd = Command::new("tmux");
    cmd.args(["-L", label, "-f", "/dev/null"])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE");
    cmd
}

/// tmux passes on focus changes within a window, but says nothing when one closes or another
/// opens. Crit needs both, to mark what finished unseen and to read the colors again, so these
/// hooks send the same reports a terminal would: focus out (`ESC [ O`) and in (`ESC [ I`).
const WINDOW_OPENED: &str = "send-keys -t =crit: -H 1b 5b 4f 1b 5b 49";
const WINDOW_CLOSED: &str =
    "if-shell -F '#{==:#{session_attached},0}' 'send-keys -t =crit: -H 1b 5b 4f'";

const KITTY_FEATURES: &str = "xterm-kitty*:RGB:clipboard:overline:strikethrough:sync:usstyle";
const NESTED_FEATURES: &str = "tmux*:RGB:clipboard:extkeys";
const SCREEN_FEATURES: &str = "screen*:RGB:clipboard:extkeys";

static HOSTED: AtomicBool = AtomicBool::new(false);

/// This process is the workspace itself, running apart from the windows that show it.
pub(crate) fn set_hosted() {
    HOSTED.store(true, Ordering::Relaxed);
}

pub(crate) fn hosted() -> bool {
    HOSTED.load(Ordering::Relaxed)
}

/// A running workspace skips normal startup. Keep its panes intact and
/// update the executables used by future launches. The Rex client is already
/// registered here, so a detach must be able to cancel the wait.
fn on_reconnect(listener: &viewer::Listener) -> Result<bool> {
    let release = crate::self_update::refresh();
    let mut checks = crate::updates::start(None);
    let started = std::time::Instant::now();
    let mut announced = false;
    loop {
        checks.poll();
        if !checks.is_running() && release.as_ref().is_none_or(|job| job.is_finished()) {
            return Ok(true);
        }
        if !announced && started.elapsed() >= Duration::from_millis(160) {
            eprintln!("Checking for updates...");
            announced = true;
        }
        let interval = Duration::from_millis(80);
        if listener.wait_for_detach(interval)? {
            return Ok(false);
        }
    }
}

/// A tmux client shows the workspace at once, and the same updates run beside it. An installer
/// still busy when the window closes finishes under its own watchdog.
fn update_beside_client() {
    let _ = std::thread::Builder::new()
        .name("reconnect-updates".into())
        .spawn(|| {
            let _release = crate::self_update::refresh();
            let mut checks = crate::updates::start(None);
            while checks.is_running() {
                checks.poll();
                std::thread::sleep(Duration::from_millis(80));
            }
        });
}

fn tmux_clients(label: &str) -> Result<Option<usize>> {
    let out = tmux(label)
        .args([
            "display-message",
            "-p",
            "-t",
            "=crit:",
            "#{session_attached}",
        ])
        .output()
        .context("checking for a persistent tmux workspace")?;
    let clients = out.stdout.trim_ascii();
    if !out.status.success() || clients.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        std::str::from_utf8(clients)?
            .parse()
            .context("reading the tmux client count")?,
    ))
}

fn server_label(state: &Path) -> String {
    let hash = format!("{:x}", Sha256::digest(state.as_os_str().as_bytes()));
    format!("crit-{}", &hash[..20])
}

fn frontend_args(args: &[OsString]) -> Result<Vec<OsString>> {
    let program = crate::self_update::frontend_executable()?.into_os_string();
    Ok([program, crate::FRONTEND_ARG.into()]
        .into_iter()
        .chain(args.iter().cloned())
        .collect())
}

// A single shell-word stream passed to /bin/sh keeps every argument literal, including a
// standalone semicolon (which tmux otherwise consumes as its own command separator).
fn launch_line(argv: &[OsString]) -> OsString {
    let mut command = b"exec".to_vec();
    for arg in argv {
        command.extend_from_slice(b" '");
        for byte in arg.as_bytes() {
            if *byte == b'\'' {
                command.extend_from_slice(b"'\\''");
            } else {
                command.push(*byte);
            }
        }
        command.push(b'\'');
    }
    OsString::from_vec(command)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenMode {
    Auto { start_requested: bool },
    Resume,
    Attach,
}

pub fn detach(args: &[OsString]) -> Result<()> {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    ensure!(args.is_empty(), "crit detach takes no arguments");
    let state = restore::state_directory()?;
    if viewer::detach(&state)? {
        return Ok(());
    }
    let canonical = crate::worktree::canonical_path(&state)?;
    if crate::updates::locate("tmux")?.is_some()
        && let (label, Some(_)) = tmux_workspace(&state, &canonical)?
    {
        return Err(tmux(&label).args(["detach-client", "-s", "=crit"]).exec())
            .context("disconnecting the persistent Crit clients");
    }
    anyhow::bail!("there are no attached Crit viewers for this profile")
}

/// Disconnects the window that asked, whose key was the last one pressed. The workspace keeps
/// running, and so does any other window showing it.
pub(crate) fn leave() -> Result<()> {
    if viewer::detach(&restore::state_directory()?)? {
        return Ok(());
    }
    // TMUX names the server this process runs in. Without a target, tmux picks the client used
    // last.
    let out = Command::new("tmux")
        .arg("detach-client")
        .output()
        .context("disconnecting this Crit window")?;
    ensure!(
        out.status.success(),
        "disconnecting this Crit window: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// Another multiplexer keeps Crit running by itself, unless it goes with its window.
fn nested() -> bool {
    let set = |key| std::env::var_os(key).is_some();
    ["STY", "REX_SESSION", "REX_BLOCK"].into_iter().any(set)
        || std::env::var_os("TMUX")
            .is_some_and(|tmux| !belongs_to_a_program(&tmux) && !outer_tmux_ends_with_its_window())
}

/// People's own servers are where tmux puts them. One at another path was started by a program
/// for itself: each Workbox window has one, and stops it on closing.
fn belongs_to_a_program(tmux: &OsStr) -> bool {
    let socket = tmux.as_bytes().split(|byte| *byte == b',').next();
    let directory =
        socket.and_then(|path| Path::new(OsStr::from_bytes(path)).parent()?.file_name());
    // SAFETY: getuid reads one number and cannot fail.
    let own = format!("tmux-{}", unsafe { libc::getuid() });
    directory != Some(OsStr::new(&own))
}

fn outer_tmux_ends_with_its_window() -> bool {
    Command::new("tmux")
        .args([
            "display-message",
            "-p",
            "#{exit-unattached} #{destroy-unattached}",
        ])
        .output()
        .is_ok_and(|out| {
            out.status.success()
                && out
                    .stdout
                    .split(u8::is_ascii_whitespace)
                    .any(|value| !matches!(value, b"" | b"0" | b"off"))
        })
}

/// Shows the workspace until its window closes or disconnects. The launcher stays to set up
/// this terminal, which the workspace behind tmux cannot reach.
fn show(mut client: Command, label: &str, outer: &OuterKeys) -> Result<()> {
    let native = restore::peek()
        .ok()
        .flatten()
        .is_some_and(|saved| saved.native_keys);
    outer.enter()?;
    let shown = outer.mark_native(native).and_then(|()| {
        client
            .status()
            .context("opening the dedicated Crit tmux client")
    });
    outer.leave()?;
    let status = shown?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    if tmux_clients(label)?.is_some() {
        println!("Crit is still running. Run crit to return to it.");
    }
    Ok(())
}

fn tmux_workspace(state: &Path, canonical: &Path) -> Result<(String, Option<usize>)> {
    let label = server_label(canonical);
    if let Some(clients) = tmux_clients(&label)? {
        return Ok((label, Some(clients)));
    }
    // Old builds used the original path spelling, including /tmp on macOS.
    if state != canonical {
        let legacy = server_label(state);
        if let Some(clients) = tmux_clients(&legacy)? {
            return Ok((legacy, Some(clients)));
        }
    }
    Ok((label, None))
}

pub(crate) fn open(mode: OpenMode, args: &[OsString], outer: &OuterKeys) -> Result<bool> {
    let explicit = mode == OpenMode::Attach;
    let nested = nested();
    if !explicit && nested {
        return Ok(false);
    }
    let state = restore::state_directory()?;
    let canonical = crate::worktree::canonical_path(&state)?;
    let through_tmux = outer.works_through_tmux();
    let has_tmux = crate::updates::locate("tmux").ok().flatten().is_some();
    let (label, existing_tmux) = if has_tmux {
        tmux_workspace(&state, &canonical)?
    } else {
        (server_label(&canonical), None)
    };
    if let Some(clients) = existing_tmux {
        if let OpenMode::Auto { start_requested } = mode
            && (clients > 0 || start_requested)
        {
            return Ok(false);
        }
    } else {
        crate::self_update::before_open();
        if !nested
            && args.iter().all(|arg| arg.to_str().is_some())
            && let Some(rex) = rex::Rex::discover()
        {
            return rex.open(&state, &label, args, mode);
        }
        if !has_tmux {
            ensure!(
                !explicit,
                "crit attach needs a running local Rex server with Rex Rune, or tmux"
            );
            return Ok(false);
        }
        if !explicit && !through_tmux {
            return Ok(false);
        }
    }
    let mut client = tmux(&label);
    // Apply the policy before attaching so live workspaces created by older versions
    // also keep their full size when a smaller terminal becomes active. Every key belongs to
    // Crit and its panes, Ctrl+B included, and so do clipboard writes.
    client
        .args(["start-server", ";"])
        .args(["set", "-gw", "window-size", "largest", ";"])
        .args(["set", "-gwq", "allow-passthrough", "on", ";"])
        .args(["set", "-g", "prefix", "None", ";"])
        .args(["set", "-s", "set-clipboard", "on", ";"])
        // Esc is a key here, and older versions hold it back for half a second.
        .args(["set", "-s", "escape-time", "10", ";"])
        // What tmux cannot find out by itself, about Kitty and about a tmux around this one,
        // which passes on modified keys only when asked. Versions before 3.2 have no such option.
        .args(["set", "-sq", "terminal-features[90]", KITTY_FEATURES, ";"])
        .args(["set", "-sq", "terminal-features[91]", NESTED_FEATURES, ";"])
        .args(["set", "-sq", "terminal-features[92]", SCREEN_FEATURES, ";"])
        .args(["set-hook", "-g", "client-attached", WINDOW_OPENED, ";"])
        .args(["set-hook", "-g", "client-detached", WINDOW_CLOSED, ";"]);
    if existing_tmux.is_some() {
        update_beside_client();
        // resize-window can leave a window-specific override in an existing workspace.
        client
            .args(["set", "-wu", "-t", "=crit:", "window-size", ";"])
            .args(["attach-session", "-t", "=crit"]);
    } else {
        // An ordinary Crit window may own this profile's snapshot. Starting a second one
        // would open a disposable workspace with no restoration or saving.
        if let Err(error) = restore::Store::open()
            && tmux_clients(&label)?.is_none()
        {
            if !explicit && error.is::<restore::Busy>() {
                return Ok(false);
            }
            return Err(error.context("cannot open a persistent workspace for this profile"));
        }
        client
            .args([
                "set",
                "-g",
                "status",
                "off",
                ";",
                "set",
                "-s",
                "focus-events",
                "on",
                ";",
                "set",
                "-sq",
                "extended-keys",
                "on",
                ";",
                "set",
                "-sq",
                "extended-keys-format",
                "csi-u",
                ";",
                "new-session",
                "-A",
                "-s",
                "crit",
                "--",
                "/bin/sh",
                "-c",
            ])
            .arg(launch_line(&frontend_args(args)?));
    }
    // Ghostty routes its shortcuts only for a workspace running right in its window.
    let outer = match outer {
        OuterKeys::Kitty => outer,
        _ => &OuterKeys::None,
    };
    show(client, &label, outer)?;
    Ok(true)
}
