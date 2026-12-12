mod rex;
mod viewer;

use crate::restore;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

pub(crate) const HELP: &str = "crit attach [--fresh] [--repo PATH] [--agent NAME]
  Open a persistent Crit workspace or reconnect to the running one.
  Uses a running local Rex server with Rex Rune in a graphical login, or tmux in a terminal.
  Startup options apply when creating the workspace.
  tmux gives this workspace one screen sized to the widest and tallest attached terminals.
  Smaller terminals show the area around the cursor. For a chat that fits each device,
  open Crit on each paired personal device and select the chat in its top row.
  Close the Rex Rune window to disconnect. In tmux use Ctrl+B then d.
  F10 exits Crit and saves its workspace.
crit detach
  Disconnect clients from this profile's persistent workspace and keep its panes running.";

fn tmux(label: &str) -> Command {
    let mut cmd = Command::new("tmux");
    cmd.args(["-L", label, "-f", "/dev/null"])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE");
    cmd
}

/// A running workspace skips normal startup. Keep its panes intact and
/// update the executables used by future launches. A Rex client is already
/// registered here, so a detach must be able to cancel the wait.
fn on_reconnect(listener: Option<&viewer::Listener>) -> Result<bool> {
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
        if let Some(listener) = listener {
            if listener.wait_for_detach(interval)? {
                return Ok(false);
            }
        } else {
            std::thread::sleep(interval);
        }
    }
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
    Ok([program, crate::FRONTEND_ARG.into(), "--no-kitty".into()]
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

pub(crate) fn open(mode: OpenMode, args: &[OsString], outer_keys: bool) -> Result<bool> {
    let explicit = mode == OpenMode::Attach;
    let nested = ["TMUX", "STY", "REX_SESSION", "REX_BLOCK"]
        .iter()
        .any(|k| std::env::var_os(k).is_some());
    if !explicit && nested {
        return Ok(false);
    }
    let state = restore::state_directory()?;
    let canonical = crate::worktree::canonical_path(&state)?;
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
        if !explicit && outer_keys {
            return Ok(false);
        }
    }
    let mut client = tmux(&label);
    // Apply the policy before attaching so live workspaces created by older versions
    // also keep their full size when a smaller terminal becomes active.
    client
        .args(["start-server", ";"])
        .args(["set", "-gw", "window-size", "largest", ";"]);
    if existing_tmux.is_some() {
        on_reconnect(None)?;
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
    Err(client.exec()).context("opening the dedicated Crit tmux client")
}
