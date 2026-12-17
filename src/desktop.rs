//! Run the optional native window without imposing a graphical dependency on the TUI.
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::{Result, bail};
use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
#[cfg(target_os = "linux")]
use std::process::Command;

#[cfg(not(target_os = "linux"))]
pub fn run(_args: &[OsString]) -> Result<()> {
    bail!("The native GTK desktop window is unavailable on macOS; run crit in a terminal")
}

#[cfg(target_os = "linux")]
pub fn run(args: &[OsString]) -> Result<()> {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        println!(
            "crit desktop [--theme dark|light] [--fresh] [--repo PATH] [--agent NAME]\nOpen the Crit workspace in a native Linux window (GTK 3, VTE 2.91 and Python PyGObject)."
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
    crate::self_update::before_open();
    let lease = crate::self_update::desktop_lease()?;
    command.env("CRIT_DESKTOP_EXE_FD", lease.as_raw_fd().to_string());
    Err(command.exec()).context("starting the native Crit window with python3")
}
