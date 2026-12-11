mod rex;
mod viewer;

use crate::restore;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

const HELP: &str = "crit attach [--fresh] [--repo PATH] [--agent NAME]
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

fn has_session(label: &str) -> Result<bool> {
    Ok(tmux(label)
        .args(["has-session", "-t", "=crit"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not start tmux for persistent Crit sessions")?
        .success())
}

fn server_label(state: &Path) -> String {
    let hash = format!("{:x}", Sha256::digest(state.as_os_str().as_bytes()));
    format!("crit-{}", &hash[..20])
}

// A single shell-word stream passed to /bin/sh keeps every argument literal, including a
// standalone semicolon (which tmux otherwise consumes as its own command separator).
fn launch_line(program: &OsStr, args: &[OsString]) -> OsString {
    let mut command = b"exec".to_vec();
    for arg in std::iter::once(program)
        .chain([OsStr::new(crate::FRONTEND_ARG), OsStr::new("--no-kitty")])
        .chain(args.iter().map(OsString::as_os_str))
    {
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
    Auto,
    Resume,
    Attach,
}

pub fn run(detach: bool, args: &[OsString]) -> Result<()> {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    if detach {
        anyhow::ensure!(args.is_empty(), "crit detach takes no arguments");
        let state = restore::state_directory()?;
        if viewer::detach(&state)? {
            return Ok(());
        }
        let canonical = crate::worktree::canonical_path(&state)?;
        let (label, exists) = tmux_workspace(&state, &canonical)?;
        anyhow::ensure!(
            exists,
            "there is no connected persistent Crit workspace for this profile"
        );
        return Err(tmux(&label).args(["detach-client", "-s", "=crit"]).exec())
            .context("disconnecting the persistent Crit clients");
    }
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--fresh" | "--no-kitty") => {}
            Some(option @ ("--repo" | "--agent" | "--agent-cpu")) => {
                let value = iter
                    .next()
                    .with_context(|| format!("{option} needs a value"))?;
                match option {
                    "--agent" => {
                        let kind = crate::utf8(option, value.clone())?;
                        crate::intent::Agent::from_kind(&kind)
                            .with_context(|| format!("unsupported agent {kind:?}"))?;
                    }
                    "--agent-cpu" => {
                        crate::validate_legacy_agent_cpu(value.clone())?;
                    }
                    _ => {}
                }
            }
            _ => bail!("unknown attach option {arg:?}; use crit attach --help"),
        }
    }
    if crate::terminal::inside_crit_pane() {
        bail!("a Crit pane is already open; run crit attach from another terminal");
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("crit attach needs an interactive terminal");
    }
    crate::self_update::on_open();
    open(OpenMode::Attach, args, false).map(|_| ())
}

fn tmux_workspace(state: &Path, canonical: &Path) -> Result<(String, bool)> {
    let label = server_label(canonical);
    if has_session(&label)? {
        return Ok((label, true));
    }
    if state != canonical {
        let legacy = server_label(state);
        if has_session(&legacy)? {
            return Ok((legacy, true));
        }
    }
    Ok((label, false))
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
    let has_tmux = crate::updates::locate("tmux")?.is_some();
    let (label, existing_tmux) = if has_tmux {
        tmux_workspace(&state, &canonical)?
    } else {
        (server_label(&canonical), false)
    };
    if existing_tmux {
        if mode == OpenMode::Auto {
            let clients = tmux(&label)
                .args([
                    "display-message",
                    "-p",
                    "-t",
                    "=crit:",
                    "#{session_attached}",
                ])
                .output()?;
            if !clients.status.success() || clients.stdout.trim_ascii() != b"0" {
                return Ok(false);
            }
        }
    } else {
        if !nested && let Some(rex) = rex::Rex::discover() {
            return rex.open(&state, &server_label(&canonical), args, mode);
        }
        if !explicit && (!has_tmux || outer_keys) {
            return Ok(false);
        }
    }
    let mut client = tmux(&label);
    // Apply the policy before attaching so live workspaces created by older versions
    // also keep their full size when a smaller terminal becomes active.
    client
        .args(["start-server", ";"])
        .args(["set", "-gw", "window-size", "largest", ";"]);
    if existing_tmux {
        // resize-window can leave a window-specific override in an existing workspace.
        client
            .args(["set", "-wu", "-t", "=crit:", "window-size", ";"])
            .args(["attach-session", "-t", "=crit"]);
    } else {
        // An ordinary Crit window may own this profile's snapshot. Starting a second one
        // would open a disposable workspace with no restoration or saving.
        if let Err(error) = restore::Store::open()
            && !has_session(&label)?
        {
            if !explicit && error.is::<restore::Busy>() {
                return Ok(false);
            }
            return Err(error.context("cannot open a persistent workspace for this profile"));
        }
        let executable = crate::self_update::frontend_executable()?;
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
            .arg(launch_line(executable.as_os_str(), args));
    }
    Err(client.exec()).context("opening the dedicated Crit tmux client")
}
