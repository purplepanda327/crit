//! Each Crit-launched Rex viewer has a private FIFO. A detach request wakes the
//! launcher that owns the child. The same FIFO wakes on child exit without polling.
use anyhow::{Context, Result, ensure};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const PREFIX: &str = "rex-view-";
const PIPE: &str = "detach";

fn writers(state: &Path, detach: bool) -> Result<bool> {
    let mut found = false;
    for entry in fs::read_dir(state)? {
        let entry = entry?;
        if !entry.file_name().as_bytes().starts_with(PREFIX.as_bytes())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let path = entry.path().join(PIPE);
        match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(mut writer) if writer.metadata()?.file_type().is_fifo() => {
                if detach {
                    let lease = match File::open(entry.path()) {
                        Ok(dir) => dir,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e.into()),
                    };
                    if let Err(e) = writer.write_all(b"d")
                        && e.kind() != io::ErrorKind::BrokenPipe
                    {
                        return Err(e.into());
                    }
                    // A subsequent plain launch can now reconnect to the same workspace.
                    lease.lock_shared()?;
                }
                found = true;
            }
            Ok(_) => {}
            Err(e)
                if e.raw_os_error() == Some(libc::ENXIO) || e.kind() == io::ErrorKind::NotFound =>
            {
                // The terminal may have closed the launcher with SIGHUP. Registration and
                // scanning hold the profile directory lock, so a new pipe cannot be lost.
                let _ = fs::remove_file(path);
                let _ = fs::remove_dir(entry.path());
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(found)
}

pub(super) fn active(state: &Path) -> Result<bool> {
    writers(state, false)
}

pub(super) fn detach(state: &Path) -> Result<bool> {
    if !state.is_dir() {
        return Ok(false);
    }
    let dir = crate::restore::private_directory(state)?;
    dir.lock()?;
    writers(state, true)
}

pub(super) struct Listener {
    directory: tempfile::TempDir,
    receiver: File,
    _lease: File,
}

impl Listener {
    pub(super) fn new(state: &Path) -> Result<Self> {
        let directory = tempfile::Builder::new().prefix(PREFIX).tempdir_in(state)?;
        let path = directory.path().join(PIPE);
        let name = CString::new(path.as_os_str().as_bytes())?;
        if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
            return Err(io::Error::last_os_error()).context("creating Rex viewer detach pipe");
        }
        let receiver = OpenOptions::new().read(true).write(true).open(path)?;
        let lease = File::open(directory.path())?;
        lease.lock()?;
        Ok(Self {
            directory,
            receiver,
            _lease: lease,
        })
    }

    pub(super) fn run(mut self, cmd: &mut Command) -> Result<()> {
        let wake = OpenOptions::new()
            .write(true)
            .open(self.directory.path().join(PIPE))?;
        let registered = signal_hook::low_level::pipe::register(libc::SIGCHLD, wake)?;
        let result = self.wait(cmd);
        signal_hook::low_level::unregister(registered);
        result
    }

    fn wait(&mut self, cmd: &mut Command) -> Result<()> {
        let mut child = cmd.spawn().context("starting the Rex viewer")?;
        let mut wake = [0; 32];
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "Rex viewer exited with {status}");
                return Ok(());
            }
            match self.receiver.read(&mut wake) {
                Ok(n) if wake[..n].contains(&b'd') => {
                    // This handle belongs only to the frontend we spawned. The server
                    // and the Crit process in its terminal have independent lifetimes.
                    if unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) } == 0 {
                        let deadline = Instant::now() + Duration::from_millis(500);
                        while Instant::now() < deadline {
                            if child.try_wait()?.is_some() {
                                return Ok(());
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                    child.kill()?;
                    child.wait()?;
                    return Ok(());
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}
