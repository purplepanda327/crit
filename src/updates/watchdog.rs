//! Detached deadline keeper for systems without coreutils timeout.
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    process::Command,
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use std::{io, os::unix::process::ExitStatusExt, process::ExitStatus, sync::mpsc};

#[cfg(not(target_os = "linux"))]
pub(super) fn command(
    deadline: Duration,
    grace: Duration,
    path: &std::path::Path,
    arguments: &[impl AsRef<std::ffi::OsStr>],
) -> Result<Command> {
    let exe = crate::platform::running_executable()?;
    let deadline = deadline.as_millis().to_string();
    let grace = grace.as_millis().to_string();
    #[cfg(not(test))]
    let command = {
        let mut command = Command::new(exe);
        command
            .args(["__update-watchdog", &deadline, &grace])
            .arg(path)
            .args(arguments);
        command
    };
    #[cfg(test)]
    let command = {
        // libtest's banner must not contaminate the updater version/diagnostic.
        let args: Vec<&std::ffi::OsStr> = [
            std::ffi::OsStr::new(&deadline),
            std::ffi::OsStr::new(&grace),
            path.as_os_str(),
        ]
        .into_iter()
        .chain(arguments.iter().map(AsRef::as_ref))
        .collect();
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "exec 3>&1 4>&2; exec >/dev/null 2>&1; exec \"$@\"",
                "crit-watchdog-test",
            ])
            .arg(exe)
            .args([
                "--exact",
                "updates::watchdog::tests::watchdog_process_fixture",
                "--nocapture",
            ])
            .env("CRIT_WATCHDOG_TEST_ARGS", serde_json::to_string(&args)?);
        command
    };
    Ok(command)
}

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
    #[cfg(target_os = "linux")]
    use run_linux as supervise;
    #[cfg(not(target_os = "linux"))]
    use run_posix as supervise;
    supervise(deadline, grace, program, arguments)
}

#[cfg(target_os = "linux")]
fn run_linux(
    deadline: Duration,
    grace: Duration,
    program: &OsString,
    arguments: &[OsString],
) -> Result<()> {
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

#[cfg(any(not(target_os = "linux"), test))]
fn run_posix(
    deadline: Duration,
    grace: Duration,
    program: &OsString,
    arguments: &[OsString],
) -> Result<()> {
    use crate::terminal::posix::{child_exited, exit_with_status, reap, signal_group};
    use std::os::unix::process::CommandExt;
    // An inherited SIG_IGN would autoreap the leader before we can finish its process group.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    let leader = Command::new(program)
        .args(arguments)
        .process_group(0)
        .spawn()
        .with_context(|| format!("start {program:?}"))?
        .id() as libc::pid_t;
    let end = Instant::now() + deadline;
    let kill_at = end + grace;
    let mut expired = false;
    #[cfg(target_os = "macos")]
    let mut events = crate::terminal::posix::ProcessEvents::watch(leader).ok();
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut wait_until = |deadline: Instant| {
        #[cfg(target_os = "macos")]
        if let Some(watch) = &events {
            let event = watch.wait(Some(deadline));
            // NOTE_EXIT is one-shot. Continue checking waitid even if the kernel has
            // signalled exit before the status is available to this parent.
            if !matches!(event, Ok(None)) {
                events = None;
            }
            if event.is_ok() {
                return;
            }
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(25)),
        );
    };
    loop {
        if child_exited(leader, true)? {
            // Keep the group pinned until its remaining members have been signalled.
            // Unlike a Linux subreaper, this cannot clean up jobs that change groups.
            signal_group(leader, libc::SIGKILL);
            let status = reap(leader)?;
            if expired {
                std::process::exit(124);
            }
            exit_with_status(status, None);
        }
        let now = Instant::now();
        if now >= kill_at {
            signal_group(leader, libc::SIGKILL);
            let reap_by = now + Duration::from_secs(1);
            while !child_exited(leader, true)? && Instant::now() < reap_by {
                wait_until(reap_by);
            }
            if child_exited(leader, true)? {
                reap(leader)?;
            }
            std::process::exit(124);
        }
        if now >= end && !expired {
            signal_group(leader, libc::SIGTERM);
            expired = true;
        }
        let next = if expired { kill_at } else { end };
        wait_until(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn watchdog_process_fixture() {
        let Ok(args) = std::env::var("CRIT_WATCHDOG_TEST_ARGS") else {
            return;
        };
        unsafe {
            assert!(libc::dup2(3, libc::STDOUT_FILENO) >= 0);
            assert!(libc::dup2(4, libc::STDERR_FILENO) >= 0);
            libc::close(3);
            libc::close(4);
        }
        let args: Vec<OsString> = serde_json::from_str(&args).unwrap();
        run(&args).unwrap();
    }

    #[test]
    fn portable_watchdog_fixture() {
        let Ok(script) = std::env::var("CRIT_POSIX_WATCHDOG_FIXTURE") else {
            return;
        };
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
        run_posix(
            Duration::from_millis(200),
            Duration::from_millis(50),
            &OsString::from("/bin/sh"),
            &["-c".into(), script.into()],
        )
        .unwrap();
    }

    #[test]
    fn portable_watchdog_reports_status_and_clears_a_timed_out_process_group() {
        for (script, code) in [("exit 37", 37), ("trap '' TERM; sleep 3 & wait", 124)] {
            let started = Instant::now();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "updates::watchdog::tests::portable_watchdog_fixture",
                ])
                .env("CRIT_POSIX_WATCHDOG_FIXTURE", script)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(code));
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "a descendant held the output pipe"
            );
        }
    }
}
