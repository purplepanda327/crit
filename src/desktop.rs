//! Run the optional native window without imposing a graphical dependency on the TUI.
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::Command;

pub fn run(args: &[OsString]) -> Result<()> {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        println!(
            "crit desktop [--theme dark|light] [--fresh] [--repo PATH] [--agent NAME] [--agent-cpu PERCENT]\nOpen the Crit workspace in a native Linux window (GTK 3, VTE 2.91 and Python PyGObject)."
        );
        return Ok(());
    }
    let mut command = Command::new("python3");
    command
        .args([
            "-I",
            "-c",
            concat!(
                include_str!("../integrations/desktop_palette.py"),
                "\n",
                include_str!("../integrations/desktop.py")
            ),
        ])
        .arg(std::env::current_exe().context("locating the Crit executable")?);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--theme") => {
                let theme = args.next().context("--theme requires dark or light")?;
                if !matches!(theme.to_str(), Some("dark" | "light")) {
                    bail!("--theme requires dark or light");
                }
                command.env("CRIT_DESKTOP_THEME", theme);
            }
            Some("--repo" | "--agent" | "--agent-cpu") => {
                command.arg(arg).arg(
                    args.next()
                        .with_context(|| format!("{arg:?} requires a value"))?,
                );
            }
            Some("--fresh" | "--no-kitty") => {
                command.arg(arg);
            }
            _ => bail!("unknown desktop option {arg:?}; use crit desktop --help"),
        }
    }
    Err(command.exec()).context("starting the native Crit window with python3")
}
