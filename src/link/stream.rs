//! A job's terminal, shown on a paired device.
//!
//! The pane that runs the job stays in its own window. A viewer on the other device gets what
//! the program prints and sends what its user types, as frames on one connection. Only the
//! device that paired with a command can open that connection, whichever end it is: it dials,
//! and `crit link serve` on the other device finds that device's end waiting by a socket in the
//! state directory. A window's end is a child process, so that no window holds a connection.

use super::{
    DeviceId, JobId, RequestId,
    protocol::Timing,
    requests::{Note, View},
    store::{Config, Dirs, Peer, Subscription, secret_eq},
    sync,
    transport::{DialChild, Flags, ready},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::{
            fs::DirBuilderExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime},
};

/// What the program printed, or what the viewer typed. An empty input frame
/// releases the viewer's size claim on hosts that still track one.
pub(crate) const DATA: u8 = 0;
/// The viewer's size: rows, then columns, each as two bytes.
pub(crate) const RESIZE: u8 = 1;
/// First bytes of a snapshot backed by a PTY dedicated to this viewer.
pub(crate) const NATIVE_VIEW: &[u8] = b"\x1b]7502;native\x07";
const MAX_FRAME: usize = 64 * 1024;
/// How long one end waits for the other to arrive.
const PATIENCE: Duration = Duration::from_secs(20);

pub(crate) fn write_frame(mut output: impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    match kind {
        DATA => (),
        RESIZE if frame_size(payload).is_some() => (),
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    }
    for chunk in payload
        .chunks(MAX_FRAME)
        .chain(payload.is_empty().then_some(&[][..]))
    {
        let mut header = [kind, 0, 0, 0];
        header[1..].copy_from_slice(&(chunk.len() as u32).to_be_bytes()[1..]);
        output.write_all(&header)?;
        output.write_all(chunk)?;
    }
    output.flush()
}

/// Reads one frame into `payload` and returns its kind, or `None` once the stream has ended.
pub(crate) fn read_frame(mut input: impl Read, payload: &mut Vec<u8>) -> io::Result<Option<u8>> {
    let mut header = [0; 4];
    let read = loop {
        match input.read(&mut header) {
            Ok(0) => return Ok(None),
            Ok(count) => break count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    };
    input.read_exact(&mut header[read..])?;
    let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
    match header[0] {
        DATA if length <= MAX_FRAME => (),
        RESIZE if length == 4 => (),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    }
    payload.resize(length, 0);
    input.read_exact(payload)?;
    if header[0] == RESIZE && frame_size(payload).is_none() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(header[0]))
}

pub(crate) fn resize_frame(rows: u16, cols: u16) -> [u8; 4] {
    let (rows, cols) = (rows.to_be_bytes(), cols.to_be_bytes());
    [rows[0], rows[1], cols[0], cols[1]]
}

pub(crate) fn frame_size(payload: &[u8]) -> Option<(u16, u16)> {
    let [a, b, c, d] = *payload else {
        return None;
    };
    let (rows, cols) = (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
    valid_size(rows, cols).then_some((rows, cols))
}

pub(crate) fn valid_size(rows: u16, cols: u16) -> bool {
    (rows, cols) == bounded_size(rows, cols)
}

pub(crate) fn bounded_size(rows: u16, cols: u16) -> (u16, u16) {
    (rows.clamp(2, 1000), cols.clamp(2, 1000))
}

/// One end of a stream, joined to the other.
struct Joined {
    reader: File,
    writer: File,
    /// The transport, on the device that dialed.
    _transport: Option<DialChild>,
}

/// Subscribe before rechecking the pairing that authorized this terminal so that unpair
/// cannot slip between the initial check and the relay's first poll.
pub(super) struct Pairing<'a> {
    dirs: &'a Dirs,
    peer: &'a Peer,
    watch: Subscription,
    hosted: Option<(&'a JobId, Option<&'a Path>)>,
}

impl<'a> Pairing<'a> {
    pub fn new(dirs: &'a Dirs, peer: &'a Peer) -> Result<Self> {
        let pairing = Self {
            dirs,
            peer,
            watch: dirs.subscribe_unpair()?,
            hosted: None,
        };
        pairing.check()?;
        Ok(pairing)
    }

    fn check(&self) -> Result<()> {
        let config = self
            .dirs
            .config()?
            .context("that device is no longer paired")?;
        let peer = config
            .peers
            .iter()
            .find(|p| p.device == self.peer.device && secret_eq(&p.key, &self.peer.key))
            .context("that device is no longer paired")?;
        ensure!(
            (!config.work && !peer.work) || self.dirs.work_ready(peer)?,
            "work access is no longer enabled for this device"
        );
        if let Some((job, checkout)) = self.hosted {
            super::Requests {
                dirs: self.dirs.clone(),
            }
            .authorize_local_job(&self.peer.device, job, checkout)?;
        }
        Ok(())
    }

    fn notified(&self) -> Result<()> {
        self.watch.drain();
        self.check()
    }

    fn check_notification(&self) -> Result<()> {
        let mut watch = [pollfd(self.watch.fd(), libc::POLLIN)];
        if unsafe { libc::poll(watch.as_mut_ptr(), 1, 0) } > 0 {
            self.notified()?;
        }
        Ok(())
    }
}

fn socket_folder(dirs: &Dirs) -> Result<PathBuf> {
    let folder = dirs.root.join("streams");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)
        .with_context(|| format!("creating {}", folder.display()))?;
    Ok(folder)
}

fn socket_name(device: &DeviceId, stream: &RequestId) -> String {
    format!("{device}-{stream}.sock")
}

struct SocketPath(PathBuf);

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn listen(
    folder: &Path,
    device: &DeviceId,
    stream: &RequestId,
) -> io::Result<(UnixListener, SocketPath)> {
    let path = folder.join(socket_name(device, stream));
    // Never unlink a live listener when another request tries to claim the same rendezvous.
    let listener = UnixListener::bind(&path)?;
    let path = SocketPath(path);
    listener.set_nonblocking(true)?;
    Ok((listener, path))
}

fn halves(socket: UnixStream) -> Result<(File, File)> {
    socket.set_nonblocking(false)?;
    let reader = socket.try_clone()?;
    Ok((
        File::from(OwnedFd::from(reader)),
        File::from(OwnedFd::from(socket)),
    ))
}

fn control_peer(dirs: &Dirs, device: &DeviceId) -> Result<(Config, Peer)> {
    let mut config = dirs.config()?.context("run crit link init first")?;
    let index = config
        .peers
        .iter()
        .position(|peer| peer.device == *device)
        .context("that device is no longer paired")?;
    let peer = config.peers.swap_remove(index);
    ensure!(
        (!config.work && !peer.work) || dirs.work_ready(&peer)?,
        "work terminals require a trusted work pairing"
    );
    Ok((config, peer))
}

/// Joins this device's end of `stream` to the end on `device`. `refused` is asked while this
/// end waits: it says why the other end will not come, once it knows.
///
/// A socket path has room for about a hundred bytes, which a state directory can exceed. The
/// process therefore enters the socket's folder: only a process of its own may call this.
fn join(
    config: &Config,
    pairing: &Pairing<'_>,
    stream: &RequestId,
    dial: bool,
    mut refused: impl FnMut() -> Option<String>,
) -> Result<Joined> {
    let peer = pairing.peer;
    let mut refused = || {
        pairing
            .check_notification()
            .err()
            .map(|error| error.to_string())
            .or_else(&mut refused)
    };
    if dial {
        let timing = Timing {
            handshake: PATIENCE,
            ..Timing::DEFAULT
        };
        let dialed =
            sync::dial_terminal(config, peer, stream, timing, &mut refused).map_err(|error| {
                match refused() {
                    Some(reason) => anyhow::anyhow!("{reason}"),
                    None => error,
                }
            })?;
        let (reader, writer, transport) = dialed.into_parts();
        return Ok(Joined {
            reader,
            writer,
            _transport: Some(transport),
        });
    }
    std::env::set_current_dir(socket_folder(pairing.dirs)?)?;
    let (listener, _path) =
        listen(Path::new("."), &peer.device, stream).context("waiting for the other device")?;
    let deadline = Instant::now() + PATIENCE;
    let accepted = loop {
        match listener.accept() {
            Ok((socket, _)) => break Ok(socket),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if let Some(reason) = refused() {
                    break Err(anyhow::anyhow!("{reason}"));
                }
                let now = Instant::now();
                if now >= deadline {
                    break Err(anyhow::anyhow!(
                        "{} did not connect. Check that Crit is open there and is this version.",
                        peer.label
                    ));
                }
                // A new connection or an unpair wakes us immediately. Check the request's
                // answer between waits in case the owner refused it through the status link.
                let mut fds = [
                    pollfd(listener.as_raw_fd(), libc::POLLIN),
                    pollfd(pairing.watch.fd(), libc::POLLIN),
                ];
                ready(&mut fds, deadline.min(now + Duration::from_millis(200)))?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => break Err(error.into()),
        }
    };
    pairing.check_notification()?;
    let (reader, writer) = halves(accepted?)?;
    Ok(Joined {
        reader,
        writer,
        _transport: None,
    })
}

/// `crit link serve`, called for a stream: finds this device's end by its socket, where that
/// end may still be on its way.
pub(super) fn find(
    pairing: &Pairing<'_>,
    stream: &RequestId,
    input: RawFd,
) -> Result<(File, File)> {
    std::env::set_current_dir(socket_folder(pairing.dirs)?)?;
    let local = find_at(
        Path::new("."),
        &pairing.peer.device,
        stream,
        Instant::now() + PATIENCE - Duration::from_secs(3),
        |until| {
            let mut fds = [
                pollfd(input, libc::POLLIN),
                pollfd(pairing.watch.fd(), libc::POLLIN),
            ];
            ready(&mut fds, until)?;
            // The dialer waits for "ready" before sending terminal data. EOF or early
            // data ends the wait for a local socket that may never appear.
            ensure!(fds[0].revents == 0, "the terminal connection closed");
            if fds[1].revents != 0 {
                pairing.notified()?;
            }
            Ok(())
        },
    )?;
    pairing.check_notification()?;
    Ok(local)
}

fn find_at(
    folder: &Path,
    device: &DeviceId,
    stream: &RequestId,
    deadline: Instant,
    mut wait: impl FnMut(Instant) -> Result<()>,
) -> Result<(File, File)> {
    let path = folder.join(socket_name(device, stream));
    loop {
        match UnixStream::connect(&path) {
            Ok(socket) => return halves(socket),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                let now = Instant::now();
                ensure!(now < deadline, "no terminal waits for this connection");
                wait(deadline.min(now + Duration::from_millis(100)))?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("connecting to the waiting terminal"),
        }
    }
}

/// Passes bytes between the end that `find` found and the connection, until either closes.
pub(super) fn pipe(
    (reader, writer): (File, File),
    input: &impl AsRawFd,
    output: &impl AsRawFd,
    pairing: &Pairing<'_>,
) -> Result<()> {
    let input = File::from(sync::duplicate(input)?);
    let output = File::from(sync::duplicate(output)?);
    relay(input, writer, reader, output, pairing)
}

/// The window's end of a stream, as the child process `crit link stream`: joins `device` and
/// passes bytes between that connection and its own standard input and output.
pub(super) fn bridge(
    dirs: &Dirs,
    device: &DeviceId,
    stream: &RequestId,
    job: Option<(&JobId, Option<&Path>)>,
    listen: bool,
) -> Result<()> {
    let (config, peer) = control_peer(dirs, device)?;
    ensure!(
        job.is_some() || (!config.work && config.work_projects.is_empty()),
        "reopen this workspace with the updated Crit to share work terminals"
    );
    let mut pairing = Pairing::new(dirs, &peer)?;
    pairing.hosted = job;
    pairing.check()?;
    let input = File::from(sync::duplicate(&io::stdin())?);
    let output = File::from(sync::duplicate(&io::stdout())?);
    let Joined {
        reader,
        writer,
        _transport,
    } = join(
        &config,
        &pairing,
        stream,
        peer.command.is_some() && !listen,
        || {
            let mut fd = [pollfd(input.as_raw_fd(), 0)];
            let closed = unsafe { libc::poll(fd.as_mut_ptr(), 1, 0) } > 0;
            closed.then(|| "the pane closed".to_owned())
        },
    )?;
    relay(input, writer, reader, output, &pairing)
}

fn pollfd(fd: RawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

/// All I/O in a relay waits for the descriptor or the shared cancellation socket. A hung
/// writer cannot keep the other direction alive after EOF, or escape the transport's guard.
struct RelayIo<'a> {
    _flags: Flags,
    file: File,
    stop: &'a UnixStream,
    pairing: &'a Pairing<'a>,
    /// A stalled write must also wake when the endpoint it got bytes from closes.
    source: RawFd,
}

impl<'a> RelayIo<'a> {
    fn new(
        file: File,
        stop: &'a UnixStream,
        pairing: &'a Pairing<'a>,
        source: RawFd,
    ) -> io::Result<Self> {
        Ok(Self {
            _flags: Flags::nonblocking(file.as_raw_fd())?,
            file,
            stop,
            pairing,
            source,
        })
    }

    fn ready(&self, event: libc::c_short, wake: Option<RawFd>) -> io::Result<bool> {
        let mut fds = [
            pollfd(self.file.as_raw_fd(), event),
            pollfd(self.stop.as_raw_fd(), libc::POLLIN),
            pollfd(self.pairing.watch.fd(), libc::POLLIN),
            pollfd(self.source, 0),
            pollfd(wake.unwrap_or(-1), libc::POLLIN),
        ];
        loop {
            match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } {
                n if n > 0 => {
                    if fds[1].revents != 0 {
                        return Err(io::ErrorKind::ConnectionAborted.into());
                    }
                    if fds[2].revents != 0 {
                        self.pairing.notified().map_err(io::Error::other)?;
                    }
                    if fds[4].revents != 0 {
                        return Ok(false);
                    }
                    if fds[0].revents != 0 {
                        return Ok(true);
                    }
                    if fds[3].revents != 0 {
                        return Err(io::ErrorKind::BrokenPipe.into());
                    }
                }
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }

    fn transfer<T>(
        &mut self,
        event: libc::c_short,
        mut io: impl FnMut(&mut File) -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            self.ready(event, None)?;
            match io(&mut self.file) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                result => return result,
            }
        }
    }
}

impl Read for RelayIo<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.transfer(libc::POLLIN, |file| file.read(bytes))
    }
}

impl Write for RelayIo<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.transfer(libc::POLLOUT, |file| file.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn relay(
    input: File,
    writer: File,
    reader: File,
    output: File,
    pairing: &Pairing<'_>,
) -> Result<()> {
    let (stop, cancel) = UnixStream::pair()?;
    let mut input = RelayIo::new(input, &stop, pairing, -1)?;
    let mut writer = RelayIo::new(writer, &stop, pairing, input.file.as_raw_fd())?;
    let mut reader = RelayIo::new(reader, &stop, pairing, -1)?;
    let mut output = RelayIo::new(output, &stop, pairing, reader.file.as_raw_fd())?;
    thread::scope(|scope| -> Result<()> {
        thread::Builder::new().spawn_scoped(scope, || {
            let _ = io::copy(&mut input, &mut writer);
            let _ = cancel.shutdown(Shutdown::Write);
        })?;
        let _ = io::copy(&mut reader, &mut output);
        let _ = cancel.shutdown(Shutdown::Write);
        Ok(())
    })
}

/// A Crit pane sets its private viewer PTY to 0×0 while its tab is hidden.
fn terminal_size() -> io::Result<Option<(u16, u16)>> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(((size.ws_row, size.ws_col) != (0, 0)).then(|| bounded_size(size.ws_row, size.ws_col)))
}

/// A user can switch tabs before the helper even starts. Wait until the view is opened.
fn first_visible_size() -> io::Result<(u16, u16)> {
    if let Some(size) = terminal_size()? {
        return Ok(size);
    }
    let mut changes = signal_hook::iterator::Signals::new([libc::SIGWINCH])?;
    loop {
        // Check after registering too, so a rapid tab switch cannot lose the wakeup.
        if let Some(size) = terminal_size()? {
            return Ok(size);
        }
        changes.wait().for_each(drop);
    }
}

/// Passes every byte through while it lives, and gives the terminal back as it was.
struct Raw(libc::termios);

impl Raw {
    fn enter() -> Result<Self> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return Err(io::Error::last_os_error()).context("this is not a terminal");
        }
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error()).context("this is not a terminal");
        }
        Ok(Self(saved))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
    }
}

/// `crit link view`: shows the terminal of `job` on `device` in this terminal, and sends that
/// job what is typed here, until the job's pane or the connection closes.
pub(super) fn view(dirs: &Dirs, device: &DeviceId, job: &JobId) -> Result<()> {
    let (config, peer) = control_peer(dirs, device)?;
    super::Requests { dirs: dirs.clone() }.authorize_remote_job(device, job)?;
    let pairing = Pairing::new(dirs, &peer)?;
    let stream = RequestId::random()?;
    let local_size = first_visible_size().context("this is not a terminal")?;
    let native_view = crate::settings::Settings::load()?
        .linked_codex_view
        .is_native();
    let viewer_dials = peer.command.is_some();
    println!("Connecting to {}…", peer.label);
    dirs.post(
        device,
        Note::View(View {
            request: stream.clone(),
            job: job.clone(),
            // Older hosts take the larger of their pane and this request on each axis.
            // The smallest valid request leaves a visible host at its native size.
            rows: 2,
            cols: 2,
            native_size: native_view.then_some(local_size),
            viewer_dials,
        }),
        SystemTime::now(),
    )?;
    let refused = || {
        let answers = dirs.take_inbox(
            device,
            SystemTime::now(),
            |note| matches!(note, Note::Result(answer) if answer.request == stream),
        );
        answers.ok()?.into_iter().find_map(|note| match note {
            Note::Result(answer) if !answer.ok => Some(format!("{}: {}", peer.label, answer.text)),
            _ => None,
        })
    };
    let joined = join(&config, &pairing, &stream, viewer_dials, refused);
    dirs.retract(device, &stream);
    let Joined {
        reader,
        writer,
        _transport,
    } = joined?;

    let (stop, cancel) = UnixStream::pair()?;
    let mut reader = RelayIo::new(reader, &stop, &pairing, -1)?;
    let mut input = RelayIo::new(
        File::from(sync::duplicate(&io::stdin())?),
        &stop,
        &pairing,
        -1,
    )?;
    let mut writer = RelayIo::new(writer, &stop, &pairing, input.file.as_raw_fd())?;
    let mut output = RelayIo::new(
        File::from(sync::duplicate(&io::stdout())?),
        &stop,
        &pairing,
        reader.file.as_raw_fd(),
    )?;
    let _raw = Raw::enter()?;
    let mut snapshot = Vec::new();
    match read_frame(&mut reader, &mut snapshot)? {
        None => return Ok(()),
        Some(DATA) => (),
        _ => anyhow::bail!("invalid terminal snapshot"),
    }
    let native = snapshot.starts_with(NATIVE_VIEW);
    let resize_watch = if native {
        let (resized, mut wake) = UnixStream::pair()?;
        // Check again after installing the handler. The window may have changed during attach.
        wake.write_all(b"x")?;
        Some((
            resized,
            signal_hook::low_level::pipe::register(libc::SIGWINCH, wake)?,
        ))
    } else {
        release_view_size(&mut writer, &snapshot, local_size)?;
        None
    };
    output.write_all(&snapshot)?;
    output.flush()?;
    let viewed = thread::scope(|scope| -> io::Result<()> {
        let displayed = thread::Builder::new().spawn_scoped(scope, || {
            let result = display(&mut reader, &mut output);
            let _ = cancel.shutdown(Shutdown::Write);
            result
        })?;
        let typed = match &resize_watch {
            Some((resized, _)) => native_input(&mut input, &mut writer, resized),
            None => type_in(&mut input, &mut writer),
        };
        let _ = cancel.shutdown(Shutdown::Write);
        let displayed = displayed.join().unwrap();
        if typed
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::ConnectionAborted)
        {
            displayed
        } else {
            typed
        }
    });
    if let Some((_, signal)) = resize_watch {
        signal_hook::low_level::unregister(signal);
    }
    // An EOF can also be a dropped transport. The host's inventory tells the UI
    // whether to remove the tab. Keep transport messages out of the mirrored screen.
    viewed.context("view linked terminal")
}

fn release_view_size(
    mut writer: impl Write,
    snapshot: &[u8],
    (rows, cols): (u16, u16),
) -> io::Result<()> {
    // A hidden pane on a legacy host may have inherited the minimum request size.
    // Give that pane a usable starting grid before releasing the claim. An old host
    // without grid markers also needs an initial size to draw its first frame.
    if snapshot.starts_with(b"\x1b]7502;grid;2;2\x07") || !snapshot.starts_with(b"\x1b]7502;grid;")
    {
        write_frame(&mut writer, RESIZE, &resize_frame(rows, cols))?;
    }
    write_frame(writer, DATA, &[])
}

fn display(mut reader: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut payload = Vec::new();
    while let Some(kind) = read_frame(&mut reader, &mut payload)? {
        if kind != DATA {
            return Err(io::ErrorKind::InvalidData.into());
        }
        output.write_all(&payload)?;
        output.flush()?;
    }
    Ok(())
}

fn native_input(
    input: &mut RelayIo<'_>,
    writer: &mut RelayIo<'_>,
    mut resized: &UnixStream,
) -> io::Result<()> {
    let mut bytes = [0; 8192];
    loop {
        if !input.ready(libc::POLLIN, Some(resized.as_raw_fd()))? {
            match resized.read(&mut [0; 256]) {
                Ok(0) => return Ok(()),
                Ok(_) => (),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
            // Hidden native frontends keep their last usable size.
            if let Some((rows, cols)) = terminal_size()? {
                write_frame(&mut *writer, RESIZE, &resize_frame(rows, cols))?;
            }
            continue;
        }
        match input.file.read(&mut bytes) {
            Ok(0) => return Ok(()),
            Ok(count) => write_frame(&mut *writer, DATA, &bytes[..count])?,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

fn type_in(mut input: impl Read, mut writer: impl Write) -> io::Result<()> {
    let mut bytes = [0; 8192];
    loop {
        match input.read(&mut bytes) {
            Ok(0) => return Ok(()),
            Ok(count) => write_frame(&mut writer, DATA, &bytes[..count])?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_new_viewer_releases_a_legacy_hosts_grid_after_its_snapshot() {
        for (snapshot, needs_size) in [
            (&b"\x1b]7502;grid;66;282\x07native screen"[..], false),
            (&b"\x1b]7502;grid;2;20\x07short pane"[..], false),
            (&b"\x1b]7502;grid;2;2\x07hidden legacy pane"[..], true),
            (&b"\x1b[Hlegacy snapshot without a grid marker"[..], true),
        ] {
            let mut wire = Vec::new();
            release_view_size(&mut wire, snapshot, (42, 179)).unwrap();
            let mut wire = wire.as_slice();
            let mut payload = Vec::new();
            if needs_size {
                assert_eq!(read_frame(&mut wire, &mut payload).unwrap(), Some(RESIZE));
                assert_eq!(frame_size(&payload), Some((42, 179)));
            }
            assert_eq!(read_frame(&mut wire, &mut payload).unwrap(), Some(DATA));
            assert!(payload.is_empty() && wire.is_empty());
        }
    }

    #[test]
    fn frames_keep_their_kind_and_bytes_and_a_cut_stream_is_not_a_frame() {
        let mut wire = Vec::new();
        let long = vec![7; MAX_FRAME + 5];
        write_frame(&mut wire, DATA, b"typed").unwrap();
        write_frame(&mut wire, RESIZE, &resize_frame(40, 300)).unwrap();
        write_frame(&mut wire, DATA, b"").unwrap();
        write_frame(&mut wire, DATA, &long).unwrap();
        let mut input = &wire[..];
        let mut payload = Vec::new();
        assert_eq!(read_frame(&mut input, &mut payload).unwrap(), Some(DATA));
        assert_eq!(payload, b"typed");
        assert_eq!(read_frame(&mut input, &mut payload).unwrap(), Some(RESIZE));
        assert_eq!(frame_size(&payload), Some((40, 300)));
        assert_eq!(read_frame(&mut input, &mut payload).unwrap(), Some(DATA));
        assert!(payload.is_empty());
        // A payload that is too long for one frame arrives whole, in order, as several.
        let mut joined = Vec::new();
        while let Some(DATA) = read_frame(&mut input, &mut payload).unwrap() {
            joined.extend_from_slice(&payload);
        }
        assert_eq!(joined, long);
        assert_eq!(frame_size(b"abc"), None);
    }

    #[test]
    fn malformed_terminal_frames_cannot_be_used_as_input() {
        let mut payload = Vec::new();
        for invalid in [
            &[DATA, 1, 0, 1][..],
            &[2, 0, 0, 0],
            &[RESIZE, 0, 0, 3],
            &[RESIZE, 0, 0, 4, 0, 0, 0, 80],
            &[RESIZE, 0, 0, 4, 0, 24, 3, 233],
        ] {
            assert_eq!(
                read_frame(invalid, &mut payload).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        for truncated in [&[DATA, 0, 0][..], &[DATA, 0, 0, 2, b'a']] {
            assert_eq!(
                read_frame(truncated, &mut payload).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
        for (kind, bytes) in [(2, &b""[..]), (RESIZE, b""), (RESIZE, &[0, 1, 0, 80])] {
            let mut output = Vec::new();
            assert_eq!(
                write_frame(&mut output, kind, bytes).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert!(output.is_empty());
        }
        assert_eq!(
            display(&[RESIZE, 0, 0, 4, 0, 24, 0, 80][..], io::sink())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rendezvous_requires_both_peer_and_stream() {
        // Absolute Unix socket paths are limited to about 100 bytes, including the directory.
        let folder = tempfile::tempdir_in("/tmp").unwrap();
        let folder = folder.path();
        let owner = "1".repeat(32).parse().unwrap();
        let other_peer = "2".repeat(32).parse().unwrap();
        let stream = "3".repeat(32).parse().unwrap();
        let other_stream = "4".repeat(32).parse().unwrap();
        let (listener, path) = listen(folder, &owner, &stream).unwrap();
        let find = |peer, stream| find_at(folder, peer, stream, Instant::now(), |_| Ok(()));
        assert!(find(&other_peer, &stream).is_err());
        assert!(find(&owner, &other_stream).is_err());
        assert!(listen(folder, &owner, &stream).is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let (_, mut writer) = find(&owner, &stream).unwrap();
        writer.write_all(b"owned").unwrap();
        let (mut connected, _) = listener.accept().unwrap();
        connected
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut bytes = [0; 5];
        connected.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"owned");
        drop(path);
        assert!(find(&owner, &stream).is_err());
    }

    #[test]
    fn relay_closes_both_workers_when_viewer_leaves() {
        exercise_relay(false);
    }

    #[test]
    fn established_relay_closes_only_when_its_own_peer_is_unpaired() {
        exercise_relay(true);
    }

    fn exercise_relay(revoke: bool) {
        let profile = tempfile::tempdir().unwrap();
        let config = profile.path().join("config");
        fs::create_dir(&config).unwrap();
        let dirs = Dirs::new(&config, &profile.path().join("state"));
        dirs.init(false, || Ok("local".into())).unwrap();
        let peer = |digit: &str, label: &str| Peer {
            device: digit.repeat(32).parse().unwrap(),
            label: label.into(),
            work: false,
            work_trusted: false,
            key: digit.repeat(64),
            command: None,
        };
        let owner = peer("1", "owner");
        let other = peer("2", "other");
        dirs.finish_pair(owner.clone(), SystemTime::now()).unwrap();
        dirs.finish_pair(other, SystemTime::now()).unwrap();
        let (local, mut host) = UnixStream::pair().unwrap();
        let (remote, mut viewer) = UnixStream::pair().unwrap();
        let (reader, writer) = halves(local).unwrap();
        let (input, output) = halves(remote).unwrap();
        let (done, waited) = std::sync::mpsc::channel();
        let worker = {
            let dirs = dirs.clone();
            thread::spawn(move || {
                let pairing = Pairing::new(&dirs, &owner).unwrap();
                done.send(relay(input, writer, reader, output, &pairing))
                    .unwrap();
            })
        };
        viewer
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        host.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut bytes = [0; 4];
        host.write_all(b"show").unwrap();
        viewer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"show");
        dirs.unpair("other").unwrap();
        viewer.write_all(b"type").unwrap();
        host.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"type");
        if revoke {
            dirs.unpair("owner").unwrap();
        } else {
            drop(viewer);
        }
        waited
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
        assert_eq!(host.read(&mut bytes).unwrap(), 0);
    }
}
