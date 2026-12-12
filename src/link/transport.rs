use super::store::Subscription;
use anyhow::{Context, Result};
use std::{
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

pub(super) const MAX_LINE: usize = 64 * 1024;

pub(super) struct Stop {
    reader: io::PipeReader,
    stopped: AtomicBool,
}

impl Stop {
    pub fn new() -> io::Result<(Self, io::PipeWriter)> {
        let (reader, writer) = io::pipe()?;
        Ok((
            Self {
                reader,
                stopped: AtomicBool::new(false),
            },
            writer,
        ))
    }

    pub fn cancel(&self, writer: io::PipeWriter) {
        self.stopped.store(true, Ordering::Release);
        // Closing the only writer wakes poll even if the worker has not
        // entered it yet. Cancellation cannot get lost in a failed shutdown.
        drop(writer);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

pub(super) enum Frame<'a> {
    Line(&'a [u8]),
    Oversized,
    Timeout,
    Notified,
    Closed,
}

pub(super) struct Stream<R, W> {
    // Restore inherited stdio flags before the owned descriptors close.
    _input_flags: Flags,
    _output_flags: Flags,
    input: R,
    output: W,
    watch: Option<Subscription>,
    chunk: [u8; 8192],
    start: usize,
    end: usize,
    line: Vec<u8>,
    complete: bool,
    oversized: bool,
}

impl<R: Read + AsRawFd, W: Write + AsRawFd> Stream<R, W> {
    pub fn new(input: R, output: W) -> Result<Self> {
        Ok(Self {
            _input_flags: Flags::nonblocking(input.as_raw_fd())?,
            _output_flags: Flags::nonblocking(output.as_raw_fd())?,
            input,
            output,
            watch: None,
            chunk: [0; 8192],
            start: 0,
            end: 0,
            line: Vec::new(),
            complete: false,
            oversized: false,
        })
    }

    pub fn watch_config(&mut self, watch: Subscription) {
        self.watch = Some(watch);
    }

    pub fn input_fd(&self) -> libc::c_int {
        self.input.as_raw_fd()
    }

    /// The descriptors, unless the peer sent more than the frames that were read.
    pub fn into_inner(self) -> Option<(R, W)> {
        if self.start != self.end {
            return None;
        }
        Some((self.input, self.output))
    }

    pub fn receive(&mut self, deadline: Instant, stop: Option<&Stop>) -> io::Result<Frame<'_>> {
        self.exchange(&mut &[][..], deadline, stop)
    }

    pub fn exchange(
        &mut self,
        output: &mut &[u8],
        deadline: Instant,
        stop: Option<&Stop>,
    ) -> io::Result<Frame<'_>> {
        if self.complete {
            self.line.clear();
            self.complete = false;
            self.oversized = false;
        }
        loop {
            if stopped(stop) {
                return Ok(Frame::Closed);
            }
            if Instant::now() >= deadline {
                return Ok(Frame::Timeout);
            }
            if self.start != self.end {
                let chunk = &self.chunk[self.start..self.end];
                let newline = memchr::memchr(b'\n', chunk);
                let len = newline.unwrap_or(chunk.len());
                self.start += len + usize::from(newline.is_some());
                if !self.oversized {
                    self.oversized = self.line.len() + len > MAX_LINE;
                    if !self.oversized {
                        self.line.extend_from_slice(&chunk[..len]);
                    }
                }
                if newline.is_some() {
                    self.complete = true;
                    return Ok(if self.oversized {
                        Frame::Oversized
                    } else {
                        Frame::Line(&self.line)
                    });
                }
            }
            let mut fds = [
                libc::pollfd {
                    fd: self.input.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if output.is_empty() {
                        -1
                    } else {
                        self.output.as_raw_fd()
                    },
                    events: libc::POLLOUT,
                    revents: 0,
                },
                pollfd(stop.map(|stop| stop.reader.as_raw_fd())),
                pollfd(self.watch.as_ref().map(Subscription::fd)),
            ];
            if !ready(&mut fds, deadline)? {
                return Ok(Frame::Timeout);
            }
            if fds[2].revents != 0 {
                return Ok(Frame::Closed);
            }
            if fds[3].revents != 0 {
                self.watch.as_ref().unwrap().drain();
                return Ok(Frame::Notified);
            }
            // Either side can have more than a pipe buffer of status to send.
            if fds[1].revents != 0
                && let Err(error) = self.write_ready(output)
                && !(error.kind() == io::ErrorKind::BrokenPipe && fds[0].revents != 0)
            {
                return Err(error);
            }
            if fds[0].revents == 0 {
                continue;
            }
            match self.input.read(&mut self.chunk) {
                Ok(0) => return Ok(Frame::Closed),
                Ok(len) => {
                    self.start = 0;
                    self.end = len;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub fn send(
        &mut self,
        mut bytes: &[u8],
        deadline: Instant,
        stop: Option<&Stop>,
    ) -> io::Result<()> {
        while !bytes.is_empty() {
            let mut fds = [
                libc::pollfd {
                    fd: self.output.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                },
                pollfd(stop.map(|stop| stop.reader.as_raw_fd())),
            ];
            if stopped(stop) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if !ready(&mut fds, deadline)? {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if fds[1].revents != 0 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.write_ready(&mut bytes)?;
        }
        Ok(())
    }

    fn write_ready(&mut self, bytes: &mut &[u8]) -> io::Result<()> {
        match self.output.write(bytes) {
            Ok(0) => Err(io::ErrorKind::WriteZero.into()),
            Ok(len) => {
                *bytes = &bytes[len..];
                Ok(())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

fn pollfd(fd: Option<libc::c_int>) -> libc::pollfd {
    libc::pollfd {
        fd: fd.unwrap_or(-1),
        events: libc::POLLIN,
        revents: 0,
    }
}

pub(super) fn wait(stop: &Stop, watch: Option<&Subscription>, deadline: Instant) -> io::Result<()> {
    let mut fds = [
        pollfd(Some(stop.reader.as_raw_fd())),
        pollfd(watch.map(Subscription::fd)),
    ];
    if ready(&mut fds, deadline)? && fds[1].revents != 0 {
        watch.unwrap().drain();
    }
    Ok(())
}

pub(super) fn ready(fds: &mut [libc::pollfd], deadline: Instant) -> io::Result<bool> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        let ms = remaining
            .as_nanos()
            .div_ceil(1_000_000)
            .try_into()
            .unwrap_or(libc::c_int::MAX);
        match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) } {
            n if n > 0 => return Ok(true),
            0 => (),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

pub(super) fn stopped(stop: Option<&Stop>) -> bool {
    stop.is_some_and(Stop::is_stopped)
}

pub(super) struct Flags {
    fd: libc::c_int,
    restore: Option<libc::c_int>,
}

impl Flags {
    pub(super) fn nonblocking(fd: libc::c_int) -> io::Result<Self> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 {
            return Err(io::Error::last_os_error());
        }
        let restore = if flags & libc::O_NONBLOCK == 0 {
            if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
                return Err(io::Error::last_os_error());
            }
            Some(flags)
        } else {
            None
        };
        Ok(Self { fd, restore })
    }
}

impl Drop for Flags {
    fn drop(&mut self) {
        if let Some(flags) = self.restore {
            unsafe {
                libc::fcntl(self.fd, libc::F_SETFL, flags);
            }
        }
    }
}

pub(super) struct DialChild(Child);
pub(super) type DialStream = Stream<ChildStdout, ChildStdin>;

/// The argv stored by `crit link pair --ssh`, including in existing profiles.
pub(super) fn ssh_command(destination: &str) -> [&str; 7] {
    [
        "ssh",
        "-o",
        "BatchMode=yes",
        destination,
        "crit",
        "link",
        "serve",
    ]
}

// SSH's noninteractive PATH often omits both user prefixes on macOS and Linux.
fn ssh(destination: &str, operation: &str) -> Command {
    let mut cmd = Command::new("ssh");
    // Apple OpenSSH can unlock this login's key from Keychain after Fast User Switching
    // or a reboot. Other SSH builds on the Mac may not understand Apple's option.
    #[cfg(target_os = "macos")]
    cmd.args([
        "-o",
        "IgnoreUnknown=UseKeychain",
        "-o",
        "UseKeychain=yes",
        "-o",
        "AddKeysToAgent=yes",
    ]);
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "RemoteCommand=none",
        "-o",
        "ControlMaster=no",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=3",
        destination,
    ]);
    // Only fixed operations from this module enter the remote shell command.
    cmd.arg(format!(r#"/bin/sh -c 'for exe in "$HOME/.local/bin/crit" "$HOME/.cargo/bin/crit"; do if [ -x "$exe" ]; then exec "$exe" "$@"; fi; done; exec crit "$@"' crit link {operation}"#));
    cmd
}

fn command(argv: &[String]) -> Command {
    if let Some(destination) = argv.get(3)
        && argv == ssh_command(destination)
    {
        return ssh(destination, "serve");
    }
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command
}

impl DialChild {
    pub fn start(argv: &[String]) -> Result<(Self, DialStream)> {
        let (child, output, input) = Self::spawn(argv)?;
        Ok((child, Stream::new(output, input)?))
    }

    /// The transport with its output and its input.
    pub fn spawn(argv: &[String]) -> Result<(Self, ChildStdout, ChildStdin)> {
        Self::spawn_command(command(argv), Stdio::null())
    }

    pub(super) fn setup(destination: &str, retire: bool) -> Result<(Self, DialStream)> {
        let (child, output, input) = Self::spawn_command(
            ssh(
                destination,
                if retire {
                    "__ssh-retire-v1"
                } else {
                    "__ssh-setup-v1"
                },
            ),
            Stdio::inherit(),
        )?;
        Ok((child, Stream::new(output, input)?))
    }

    fn spawn_command(
        mut command: Command,
        stderr: Stdio,
    ) -> Result<(Self, ChildStdout, ChildStdin)> {
        let mut child = Self(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(stderr)
                .process_group(0)
                .spawn()
                .context("starting link transport")?,
        );
        let output = child.0.stdout.take().unwrap();
        let input = child.0.stdin.take().unwrap();
        Ok((child, output, input))
    }
}

impl Drop for DialChild {
    fn drop(&mut self) {
        // Keep the process-group ID reserved until all transport descendants are signalled.
        unsafe {
            libc::kill(-(self.0.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    #[test]
    fn rejecting_early_data_restores_the_inherited_descriptors_flags() {
        let (inherited, mut peer) = UnixStream::pair().unwrap();
        let flags = || unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_GETFL) };
        let before = flags();
        let mut stream = Stream::new(
            inherited.try_clone().unwrap(),
            inherited.try_clone().unwrap(),
        )
        .unwrap();
        assert_ne!(flags() & libc::O_NONBLOCK, 0);
        peer.write_all(b"ready\nearly data").unwrap();
        assert!(matches!(
            stream
                .receive(Instant::now() + Duration::from_secs(1), None)
                .unwrap(),
            Frame::Line(b"ready")
        ));
        assert!(stream.into_inner().is_none());
        assert_eq!(flags(), before);
    }
}
