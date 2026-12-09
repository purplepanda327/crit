use crate::restore;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

const HELP: &str = "crit attach [--fresh] [--repo PATH] [--agent NAME] [--agent-cpu PERCENT]
  Open a persistent Crit workspace or reconnect to the running one.
  Startup options apply when creating the workspace. Requires tmux.
  tmux gives this workspace one screen sized to the widest and tallest attached terminals.
  Smaller terminals show the area around the cursor. For a chat that fits each device,
  open Crit on each paired personal device and select the chat in its top row.
  Ctrl+B then d disconnects this terminal. F10 exits Crit and saves its workspace.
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
        .chain(std::iter::once(OsStr::new("--no-kitty")))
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

pub fn run(detach: bool, args: &[OsString]) -> Result<()> {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    if detach {
        if !args.is_empty() {
            bail!("crit detach takes no arguments");
        }
    } else {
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
                            crate::agent_cpu_percent(value.clone())?;
                        }
                        _ => {}
                    }
                }
                _ => bail!("unknown attach option {arg:?}; use crit attach --help"),
            }
        }
        if std::env::var_os("CRIT_WINDOW_PID").is_some()
            && std::env::var_os("CRIT_SESSION").is_some()
        {
            bail!("a Crit pane is already open; run crit attach from another terminal");
        }
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            bail!("crit attach needs an interactive terminal");
        }
    }
    let state = restore::state_directory()?;
    let canonical = crate::worktree::canonical_path(&state)?;
    let mut label = server_label(&canonical);
    let mut exists = has_session(&label)?;
    // Older versions named live servers from the original spelling, e.g. /tmp on macOS.
    if !exists && state != canonical {
        let legacy = server_label(&state);
        if has_session(&legacy)? {
            label = legacy;
            exists = true;
        }
    }
    let mut client = tmux(&label);
    if detach {
        if !exists {
            bail!("there is no persistent Crit workspace for this profile");
        }
        client.args(["detach-client", "-s", "=crit"]);
        return Err(client.exec()).context("disconnecting the persistent Crit clients");
    }
    // Apply the policy before attaching so live workspaces created by older versions
    // also keep their full size when a smaller terminal becomes active.
    client
        .args(["start-server", ";"])
        .args(["set", "-gw", "window-size", "largest", ";"]);
    if exists {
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
            return Err(error.context("cannot open a persistent workspace for this profile"));
        }
        let executable = std::env::current_exe().context("locating the Crit executable")?;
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
