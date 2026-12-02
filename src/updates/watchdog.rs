//! Detached deadline keeper for systems without coreutils timeout.
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    io,
    os::unix::process::ExitStatusExt,
    process::{Command, ExitStatus},
    sync::mpsc,
    time::{Duration, Instant},
};

pub(crate) fn run(args: &[OsString]) -> Result<()> {
    let [deadline, grace, program, arguments @ ..] = args else {
        anyhow::bail!("incomplete updater watchdog arguments")
    };
    let millis = |arg: &OsString| -> Result<Duration> {
        Ok(Duration::from_millis(
            arg.to_str().context("invalid deadline")?.parse()?,
        ))
    };
    let deadline = millis(deadline)?;
    let grace = millis(grace)?;
    ensure!(
        deadline <= super::UPDATE_DEADLINE && grace <= super::STOP_GRACE,
        "invalid updater deadline"
    );

    // Adopt grandchildren if an installer forks its work into the background. Only
    // this thread reaps children, so ownership stays pinned during timeout cleanup.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // Keep a private process group even when invoked directly. This supervisor
    // anchors its PGID until every tracked process has exited.
    if unsafe { libc::getpgrp() != libc::getpid() && libc::setpgid(0, 0) != 0 } {
        return Err(io::Error::last_os_error().into());
    }
    let mut signals = signal_hook::iterator::Signals::new([libc::SIGCHLD])?;
    let signal_handle = signals.handle();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("update-child-exit".into())
        .spawn(move || {
            for _ in signals.forever() {
                if matches!(tx.try_send(()), Err(mpsc::TrySendError::Disconnected(_))) {
                    break;
                }
            }
        })?;
    let leader = Command::new(program)
        .args(arguments)
        .spawn()
        .with_context(|| format!("start {program:?}"))?
        .id() as libc::pid_t;
    let end = Instant::now() + deadline;
    let kill_at = end + grace;
    // KILL is asynchronous. Allow time to reap descendants, but never keep
    // startup waiting on a process stuck in an uninterruptible kernel wait.
    let reap_by = kill_at + Duration::from_secs(1);
    let mut status = None;
    let mut expired = false;
    loop {
        let mut raw = 0;
        let pid = unsafe { libc::waitpid(-1, &mut raw, libc::WNOHANG) };
        if pid > 0 {
            if pid == leader {
                status = Some(ExitStatus::from_raw(raw));
            }
            continue;
        }
        if pid < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::ECHILD) {
                break;
            }
            return Err(err.into());
        }
        let now = Instant::now();
        let next = if now < end {
            end
        } else {
            if !expired && !grace.is_zero() {
                // Give nested package-manager helpers their whole cleanup period,
                // including those whose parent traps TERM and keeps waiting for them.
                signal_handle.add_signal(libc::SIGTERM)?;
                if unsafe { libc::kill(0, libc::SIGTERM) } != 0 {
                    return Err(io::Error::last_os_error().into());
                }
            }
            expired = true;
            if now < kill_at {
                crate::terminal::signal_descendants(std::process::id(), libc::SIGTERM);
                kill_at
            } else {
                crate::terminal::signal_descendants(std::process::id(), libc::SIGKILL);
                if now >= reap_by {
                    std::process::exit(124);
                }
                reap_by
            }
        };
        let _ = rx.recv_timeout(next.saturating_duration_since(Instant::now()));
    }
    let status = status.context("missing updater exit status")?;
    if expired {
        std::process::exit(124);
    }
    if let Some(signal) = status.signal() {
        // Propagate the child's actual termination, as the external watchdog does.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
        std::process::exit(128 + signal);
    }
    std::process::exit(status.code().unwrap_or(1))
}
