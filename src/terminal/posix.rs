use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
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
const STOP_GRACE: Duration = Duration::from_secs(2);

#[cfg(target_os = "macos")]
pub(crate) enum ProcessEvent {
    Exited(libc::pid_t),
    Signal(i32),
}

/// Darwin can watch a direct child or parent without consuming its exit status.
#[cfg(target_os = "macos")]
pub(crate) struct ProcessEvents(mio::Poll);

#[cfg(target_os = "macos")]
impl ProcessEvents {
    pub(crate) fn watch(pid: libc::pid_t) -> io::Result<Self> {
        let queue = Self(mio::Poll::new()?);
        queue.watch_exit(pid)?;
        Ok(queue)
    }

    fn watch_exit(&self, pid: libc::pid_t) -> io::Result<()> {
        self.register(pid, libc::EVFILT_PROC, libc::EV_ONESHOT, libc::NOTE_EXIT)
    }

    fn register(&self, id: i32, filter: i16, flags: u16, fflags: u32) -> io::Result<()> {
        use std::{os::fd::AsRawFd, ptr};
        let change = libc::kevent {
            ident: id as _,
            filter,
            flags: flags | libc::EV_ADD,
            fflags,
            data: 0,
            udata: ptr::null_mut(),
        };
        // mio supplies the close-on-exec kqueue. A changelist with no event slots
        // installs the filter immediately and reports registration failures via errno.
        if unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                &change,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// A timeout or EINTR returns control to the owner to recheck its absolute deadline.
    pub(crate) fn wait(&self, deadline: Option<Instant>) -> io::Result<Option<ProcessEvent>> {
        use std::{mem::MaybeUninit, os::fd::AsRawFd, ptr};
        let timeout = deadline.map(|end| {
            let left = end.saturating_duration_since(Instant::now());
            libc::timespec {
                tv_sec: left.as_secs().min(libc::time_t::MAX as u64) as _,
                tv_nsec: left.subsec_nanos().into(),
            }
        });
        let mut event = MaybeUninit::uninit();
        let count = unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                ptr::null(),
                0,
                event.as_mut_ptr(),
                1,
                timeout.as_ref().map_or(ptr::null(), ptr::from_ref),
            )
        };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        if count <= 0 {
            return Ok(None);
        }
        let event = unsafe { event.assume_init() };
        if event.flags & libc::EV_ERROR != 0 {
            return Err(io::Error::from_raw_os_error(event.data as _));
        }
        Ok(Some(if event.filter == libc::EVFILT_PROC {
            ProcessEvent::Exited(event.ident as _)
        } else {
            ProcessEvent::Signal(event.ident as _)
        }))
    }
}

// Darwin can report EPERM when both sides of fork call setpgid concurrently.
// Only the parent creates the group. One byte releases the child to take the terminal.
fn assign_pane_group(leader: libc::pid_t, mut release: io::PipeWriter) {
    if unsafe { libc::setpgid(leader, leader) } == 0 {
        let _ = release.write_all(&[1]);
    }
}

fn wait_for_pane_group(mut ready: io::PipeReader) {
    if ready.read_exact(&mut [0]).is_err() {
        // The parent exited or could not create our group.
        unsafe { libc::_exit(126) };
    }
}

fn supervise_child(parent: u32, command: &[OsString]) -> Result<()> {
    // A direct child's parent changes when it is orphaned; no PID lookup or
    // signal to an unowned process is needed, even if the window PID is reused.
    ensure!(
        unsafe { libc::getppid() } as u32 == parent,
        "pane parent changed before supervision"
    );
    super::scheduling::apply_agent_priority();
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
    let (ready, release) = io::pipe().context("opening pane process group pipe")?;
    let mut tty_mask = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    let mut inherited = tty_mask;
    unsafe {
        libc::sigemptyset(&mut tty_mask);
        for signal in INTERRUPTS.into_iter().chain([libc::SIGTTOU]) {
            libc::sigaddset(&mut tty_mask, signal);
        }
        if libc::pthread_sigmask(libc::SIG_BLOCK, &tty_mask, &mut inherited) != 0 {
            anyhow::bail!("could not block signals for pane foreground handoff");
        }
    }
    let leader = unsafe { libc::fork() };
    if leader == 0 {
        drop(release);
        wait_for_pane_group(ready);
        unsafe {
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
        let mut child = Command::new(&command[0]);
        #[cfg(target_os = "macos")]
        crate::codex_chat::prepare_direct_pane(&mut child, &command[1..]);
        #[cfg(not(target_os = "macos"))]
        child.args(&command[1..]);
        let error = child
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
    assign_pane_group(leader, release);
    drop(ready);
    unsafe {
        libc::pthread_sigmask(libc::SIG_SETMASK, &inherited, std::ptr::null_mut());
    }
    #[cfg(target_os = "macos")]
    let mut events = (|| -> io::Result<_> {
        let events = ProcessEvents::watch(parent as _)?;
        events.watch_exit(leader)?;
        for signal in INTERRUPTS {
            events.register(signal, libc::EVFILT_SIGNAL, 0, 0)?;
        }
        Ok(events)
    })()
    .ok();
    let mut closing = None;
    let done = loop {
        let done = child_exited(leader, true);
        let signal = interrupted.load(Ordering::Relaxed) as i32;
        let orphan = unsafe { libc::getppid() } as u32 != parent;
        if closing.is_none() && (orphan || signal != 0) {
            let signal = if signal == 0 { libc::SIGTERM } else { signal };
            signal_group(leader, signal);
            signal_group(leader, libc::SIGCONT);
            closing = Some((Instant::now(), signal));
        }
        if !matches!(done, Ok(false)) || closing.is_some_and(|(at, _)| at.elapsed() >= STOP_GRACE) {
            break done;
        }
        #[cfg(target_os = "macos")]
        if let Some(watch) = &events {
            match watch.wait(closing.map(|(at, _)| at + STOP_GRACE)) {
                Ok(Some(ProcessEvent::Exited(pid))) if pid == leader => break Ok(true),
                Ok(Some(ProcessEvent::Exited(_))) => {
                    // NOTE_EXIT can precede userspace observing the reparent.
                    let _ = interrupted.compare_exchange(
                        0,
                        libc::SIGTERM as _,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                }
                Ok(Some(ProcessEvent::Signal(signal))) => {
                    // Darwin queues the event before the signal handler runs.
                    interrupted.store(signal as _, Ordering::Relaxed);
                }
                Ok(None) => {}
                Err(_) => events = None,
            }
            continue;
        }
        // Registration may race an immediate exit or fail under a host restriction.
        // Keep direct-parent and signal checks working when a filter is unavailable.
        std::thread::sleep(POLL_INTERVAL);
    };
    // POSIX lets us kill the original process group while its unreaped leader
    // pins the PGID. Jobs that create a different group are outside this guarantee.
    signal_group(leader, libc::SIGKILL);
    let status = reap(leader)?;
    done?;
    exit_with_status(status, closing.map(|(_, signal)| signal));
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

    #[cfg(not(target_os = "linux"))]
    pub(super) fn wait_for_handoff(&self) -> io::Result<()> {
        let mut reaped = self.reaped.lock();
        self.done
            .wait_while_for(&mut reaped, |done| !*done, Duration::from_secs(5));
        if *reaped {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the source supervisor is still running",
            ))
        }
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
    fn pane_child_runs_only_after_its_parent_assigns_the_group() {
        for assign in [true, false] {
            let (ready, release) = io::pipe().unwrap();
            let child = unsafe { libc::fork() };
            assert!(child >= 0);
            if child == 0 {
                drop(release);
                wait_for_pane_group(ready);
                unsafe { libc::_exit(i32::from(libc::getpgrp() != libc::getpid())) };
            }
            assert_eq!(unsafe { libc::getpgid(child) }, unsafe { libc::getpgrp() });
            // An invalid target forces the parent-side failure before the child can exec.
            assign_pane_group(if assign { child } else { -1 }, release);
            drop(ready);
            let status = reap(child).unwrap();
            assert!(libc::WIFEXITED(status));
            assert_eq!(libc::WEXITSTATUS(status), if assign { 0 } else { 126 });
        }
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

    #[cfg(target_os = "macos")]
    #[test]
    fn native_exit_notice_preserves_the_childs_wait_status() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read line; exit 37"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let events = ProcessEvents::watch(pid).unwrap();
        let deadline = Instant::now() + Duration::from_millis(25);
        while Instant::now() < deadline {
            assert!(events.wait(Some(deadline)).unwrap().is_none());
        }
        drop(child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(ProcessEvent::Exited(exited)) = events.wait(Some(deadline)).unwrap() {
                assert_eq!(exited, pid);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "missing process exit notification"
            );
        }
        assert_eq!(child.wait().unwrap().code(), Some(37));
    }

    #[test]
    fn agent_inherits_background_priority() {
        let dir = tempfile::tempdir().unwrap();
        let status = fixture("priority", dir.path())
            .env("CRIT_PANE_LOW_PRIORITY", "1")
            .output()
            .unwrap()
            .status;
        assert_eq!(
            status.code(),
            Some(super::super::scheduling::background_nice(unsafe {
                libc::getpriority(libc::PRIO_PROCESS, 0)
            }))
        );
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
