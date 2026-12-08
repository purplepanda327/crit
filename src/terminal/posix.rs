use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    io,
    os::unix::process::CommandExt,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

pub fn supervise(args: &[OsString]) -> Result<()> {
    let (parent, start, command) = super::pane_arguments(args)?;
    ensure!(
        start.is_none(),
        "non-direct pane supervision is unavailable on macOS"
    );
    supervise_child(parent, command)
}

const INTERRUPTS: [i32; 4] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT];
const POLL_INTERVAL: Duration = Duration::from_millis(25);

fn supervise_child(parent: u32, command: &[OsString]) -> Result<()> {
    // A direct child's parent changes when it is orphaned; no PID lookup or
    // signal to an unowned process is needed, even if the window PID is reused.
    ensure!(
        unsafe { libc::getppid() } as u32 == parent,
        "pane parent changed before supervision"
    );
    if std::env::var_os("CRIT_PANE_LOW_PRIORITY").is_some()
        && let Err(error) = lower_own_priority()
    {
        eprintln!("crit: could not lower agent priority: {error}");
    }
    let executable = match std::env::var_os("CRIT_BIN") {
        Some(path) => path,
        None => std::env::current_exe()?.into_os_string(),
    };
    let pane = std::env::var_os("CRIT_PANE_PID");
    let pane = pane.unwrap_or_else(|| std::process::id().to_string().into());
    let interrupted = Arc::new(AtomicUsize::new(0));
    for signal in INTERRUPTS {
        signal_hook::flag::register_usize(signal, interrupted.clone(), signal as usize)?;
    }
    // An inherited SIGCHLD=SIG_IGN would autoreap the group leader.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    let mut tty_mask = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    let mut inherited = tty_mask;
    unsafe {
        libc::sigemptyset(&mut tty_mask);
        libc::sigaddset(&mut tty_mask, libc::SIGTTOU);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &tty_mask, &mut inherited) != 0 {
            anyhow::bail!("could not block SIGTTOU for pane foreground handoff");
        }
    }
    let leader = unsafe { libc::fork() };
    if leader == 0 {
        unsafe {
            if libc::setpgid(0, 0) < 0 {
                libc::_exit(126);
            }
            if libc::isatty(libc::STDIN_FILENO) == 1 {
                libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpid());
            }
            for signal in INTERRUPTS.into_iter().chain([
                libc::SIGCHLD,
                libc::SIGTTOU,
                libc::SIGTTIN,
                libc::SIGTSTP,
            ]) {
                libc::signal(signal, libc::SIG_DFL);
                libc::sigdelset(&mut inherited, signal);
            }
            libc::pthread_sigmask(libc::SIG_SETMASK, &inherited, std::ptr::null_mut());
        }
        let error = Command::new(&command[0])
            .args(&command[1..])
            .env("CRIT_AGENT_PID", std::process::id().to_string())
            .env("CRIT_PANE_PID", pane)
            .env("CRIT_BIN", executable)
            .exec();
        eprintln!("crit: launching {:?}: {error}", command[0]);
        unsafe { libc::_exit(127) };
    }
    if leader < 0 {
        return Err(io::Error::last_os_error()).context("fork pane leader");
    }
    unsafe {
        // Both sides set the group so termination cannot race its creation.
        // EACCES means the child already exec'd after its own successful setpgid.
        libc::setpgid(leader, leader);
        libc::pthread_sigmask(libc::SIG_SETMASK, &inherited, std::ptr::null_mut());
    }
    let mut closing = None;
    loop {
        let done = child_exited(leader, true);
        let signal = interrupted.load(Ordering::Relaxed) as i32;
        let orphan = unsafe { libc::getppid() } as u32 != parent;
        if closing.is_none() && (orphan || signal != 0) {
            let signal = if signal == 0 { libc::SIGTERM } else { signal };
            signal_group(leader, signal);
            signal_group(leader, libc::SIGCONT);
            closing = Some((Instant::now(), signal));
        }
        if !matches!(done, Ok(false))
            || closing.is_some_and(|(at, _)| at.elapsed() >= Duration::from_secs(2))
        {
            // POSIX lets us kill the original process group while its unreaped
            // leader pins the PGID. There is no subreaper: jobs that create a
            // different process group or session are outside this guarantee.
            signal_group(leader, libc::SIGKILL);
            let status = reap(leader)?;
            done?;
            exit_with_status(status, closing.map(|(_, signal)| signal));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn lower_own_priority() -> io::Result<()> {
    if unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) } >= 19
        || unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn child_exited(pid: libc::pid_t, nonblocking: bool) -> io::Result<bool> {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOWAIT | if nonblocking { libc::WNOHANG } else { 0 };
        if unsafe { libc::waitid(libc::P_PID, pid as _, &mut info, flags) } == 0 {
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(crate) fn signal_group(leader: libc::pid_t, signal: i32) {
    unsafe { libc::kill(-leader, signal) };
}

pub(crate) fn reap(leader: libc::pid_t) -> io::Result<i32> {
    loop {
        let mut status = 0;
        if unsafe { libc::waitpid(leader, &mut status, 0) } == leader {
            return Ok(status);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(crate) fn exit_with_status(status: i32, interrupted: Option<i32>) -> ! {
    if let Some(signal) =
        interrupted.or_else(|| libc::WIFSIGNALED(status).then(|| libc::WTERMSIG(status)))
    {
        unsafe {
            let mut mask = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, signal);
            libc::signal(signal, libc::SIG_DFL);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
            libc::raise(signal);
        }
        std::process::exit(128 + signal);
    }
    std::process::exit(libc::WEXITSTATUS(status));
}

/// Serialize reaping with signalling: the PID cannot be reused while it is in this lock.
#[cfg(any(not(target_os = "linux"), test))]
pub(super) struct PaneChild {
    pid: libc::pid_t,
    reaped: parking_lot::Mutex<bool>,
    done: parking_lot::Condvar,
}

#[cfg(any(not(target_os = "linux"), test))]
impl PaneChild {
    pub(super) fn new(pid: u32) -> Self {
        Self {
            pid: pid as _,
            reaped: parking_lot::Mutex::new(false),
            done: parking_lot::Condvar::new(),
        }
    }

    pub(super) fn wait<T>(&self, wait: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let exited = child_exited(self.pid, false);
        let mut reaped = self.reaped.lock();
        let status = exited.and_then(|_| wait());
        *reaped = true;
        self.done.notify_all();
        status
    }

    pub(super) fn terminate(&self) -> bool {
        let reaped = self.reaped.lock();
        if *reaped {
            return false;
        }
        unsafe { libc::kill(self.pid, libc::SIGTERM) };
        true
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn is_reaped(&self) -> bool {
        *self.reaped.lock()
    }

    pub(super) fn until_reaped(&self) {
        self.done
            .wait_while(&mut self.reaped.lock(), |reaped| !*reaped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Read,
        os::{fd::AsRawFd, unix::process::ExitStatusExt},
        path::Path,
        process::Stdio,
    };

    fn fixture(mode: &str, path: &Path) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "terminal::posix::tests::process_fixture",
                "--nocapture",
            ])
            .env("CRIT_POSIX_PANE_FIXTURE", mode)
            .env("CRIT_POSIX_PANE_DIR", path);
        command
    }

    #[test]
    fn process_fixture() {
        let Ok(mode) = std::env::var("CRIT_POSIX_PANE_FIXTURE") else {
            return;
        };
        let path = std::path::PathBuf::from(std::env::var_os("CRIT_POSIX_PANE_DIR").unwrap());
        if mode == "parent" {
            fixture("pane", &path).spawn().unwrap().wait().unwrap();
            return;
        }
        if mode == "priority" {
            supervise(&[
                "--parent".into(),
                unsafe { libc::getppid() }.to_string().into(),
                "--".into(),
                std::env::current_exe().unwrap().into_os_string(),
                "--exact".into(),
                "terminal::posix::tests::child_priority_fixture".into(),
            ])
            .unwrap();
        }
        let args = [
            OsString::from("--parent"),
            OsString::from(unsafe { libc::getppid() }.to_string()),
            OsString::from("--"),
            OsString::from("/bin/sh"),
            OsString::from("-c"),
            OsString::from(r#"trap '' TERM HUP; sleep 60 & echo $$ > "$1"; wait"#),
            OsString::from("pane-fixture"),
            path.join("ready").into_os_string(),
        ];
        supervise(&args).unwrap();
    }

    fn ready(path: &Path) -> i32 {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(pid) = fs::read_to_string(path.join("ready"))
                && let Ok(pid) = pid.trim().parse()
            {
                return pid;
            }
            assert!(Instant::now() < until, "pane did not launch");
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    #[test]
    fn child_priority_fixture() {
        if std::env::var_os("CRIT_POSIX_PANE_FIXTURE").as_deref()
            == Some(std::ffi::OsStr::new("priority"))
        {
            std::process::exit(unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) });
        }
    }

    #[test]
    fn agent_inherits_the_portable_priority_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let status = fixture("priority", dir.path())
            .env("CRIT_PANE_LOW_PRIORITY", "1")
            .output()
            .unwrap()
            .status;
        assert_eq!(status.code(), Some(19));
    }

    fn finish(mut stdout: std::process::ChildStdout, leader: i32) {
        // The background sleep inherits this pipe. EOF proves the whole original
        // group lost its descriptors, not just the supervised shell.
        let flags = unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(
            unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let until = Instant::now() + Duration::from_secs(6);
        loop {
            match stdout.read(&mut [0; 1024]) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("reading pane pipe: {error}"),
            }
            assert!(Instant::now() < until, "pane group retained its pipe");
            std::thread::sleep(POLL_INTERVAL);
        }
        assert_eq!(unsafe { libc::kill(leader, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn closing_a_pane_stops_its_original_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let mut supervisor = fixture("pane", dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let leader = ready(dir.path());
        let stdout = supervisor.stdout.take().unwrap();
        let child = PaneChild::new(supervisor.id());
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| child.wait(|| supervisor.wait()));
            assert!(child.terminate());
            finish(stdout, leader);
            child.until_reaped();
            assert_eq!(
                waiter.join().unwrap().unwrap().signal(),
                Some(libc::SIGTERM)
            );
            assert!(!child.terminate());
        });
    }

    #[test]
    fn losing_its_direct_parent_stops_the_pane_and_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent = fixture("parent", dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let leader = ready(dir.path());
        parent.kill().unwrap();
        parent.wait().unwrap();
        finish(parent.stdout.take().unwrap(), leader);
    }
}
