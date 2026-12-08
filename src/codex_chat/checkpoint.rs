//! Codex's local rollout writer owns a per-thread flock through its final file work.
//! The native coordinator serializes opening or removing that lock file. See
//! codex-rs/rollout/src/writer_lock.rs in the Codex 0.174.0 source.
use super::{codex_home, is_uuid};
use anyhow::{Context, Result, bail, ensure};
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Call while the managed pane still owns this exact thread. A missing or idle
/// lock cannot establish that this Codex installation honors the writer protocol.
pub(crate) fn prepare_checkpoint(thread: &str) -> Result<PendingCheckpoint> {
    PendingCheckpoint::open(&codex_home().context("Codex home is unavailable")?, thread)
}

pub(crate) struct PendingCheckpoint {
    directory: PathBuf,
    coordination: File,
    writer: File,
    name: String,
}

fn open_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("Codex's native writer lock is unavailable")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.nlink() == 1,
        "invalid Codex writer lock"
    );
    Ok(file)
}

fn same_lock(file: &File, path: &Path) -> Result<bool> {
    let held = file.metadata()?;
    let named = path.symlink_metadata()?;
    Ok((held.dev(), held.ino()) == (named.dev(), named.ino()))
}

impl PendingCheckpoint {
    fn open(home: &Path, thread: &str) -> Result<Self> {
        ensure!(is_uuid(thread), "invalid Codex thread ID");
        let directory = home.join("thread-writer-locks");
        let coordination = open_lock(&directory.join(".coordination.lock"))?;
        coordination
            .try_lock_shared()
            .context("Codex is changing its writer locks")?;
        let name = format!("{thread}.lock");
        let writer = open_lock(&directory.join(&name))?;
        match writer.try_lock() {
            Err(TryLockError::WouldBlock) => Ok(Self {
                directory,
                coordination,
                writer,
                name,
            }),
            Ok(()) => bail!("Codex has no live writer for the selected thread"),
            Err(TryLockError::Error(err)) => Err(err).context("checking the Codex thread writer"),
        }
    }

    /// The rollout can establish a finished turn or fresh activity. A quiet,
    /// incomplete turn can also be historical after a crash or resume.
    pub(crate) fn active_turn(&self) -> Option<bool> {
        super::turn::active(self.directory.parent()?, self.name.strip_suffix(".lock")?)
    }

    /// Stop the supervised pane first. Keep the returned exclusive lock alive
    /// until the checkpoint is published. A shared daemon or another subscriber
    /// still owning the thread keeps the transfer local.
    pub(crate) fn wait(self, timeout: Duration) -> Result<File> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .context("invalid Codex handoff timeout")?;
        loop {
            match self.writer.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    ensure!(!remaining.is_zero(), "Codex still owns the selected thread");
                    std::thread::sleep(remaining.min(Duration::from_millis(25)));
                }
                Err(TryLockError::Error(err)) => {
                    return Err(err).context("fencing the Codex thread");
                }
            }
        }
        ensure!(
            same_lock(
                &self.coordination,
                &self.directory.join(".coordination.lock")
            )? && same_lock(&self.writer, &self.directory.join(&self.name))?,
            "Codex changed its writer lock during handoff"
        );
        // Other threads can acquire their coordination lock now. Codex's stale
        // file sweep skips this thread while our exclusive lock is held.
        self.coordination.unlock()?;
        Ok(self.writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const ID: &str = "01a2344b-ab39-7823-be7c-63d86de42a86";
    const OTHER: &str = "01a2344b-ab39-7823-be7c-63d86de42a87";

    fn fixture() -> (tempfile::TempDir, PathBuf, File) {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("thread-writer-locks");
        fs::create_dir(&dir).unwrap();
        File::create(dir.join(".coordination.lock")).unwrap();
        let owner = File::create(dir.join(format!("{ID}.lock"))).unwrap();
        owner.try_lock().unwrap();
        (home, dir, owner)
    }

    #[test]
    fn uninterrupted_shared_writer_and_unknown_identity_keep_ownership_local() {
        let (home, _, owner) = fixture();
        let pending = PendingCheckpoint::open(home.path(), ID).unwrap();
        assert!(pending.wait(Duration::from_millis(20)).is_err());
        assert!(PendingCheckpoint::open(home.path(), OTHER).is_err());
        assert!(PendingCheckpoint::open(home.path(), "../another").is_err());
        owner.unlock().unwrap();
        assert!(PendingCheckpoint::open(home.path(), ID).is_err());
    }

    #[test]
    fn releasing_exact_writer_fences_only_that_thread_through_export() {
        let (home, dir, owner) = fixture();
        let pending = PendingCheckpoint::open(home.path(), ID).unwrap();
        let coordination = open_lock(&dir.join(".coordination.lock")).unwrap();
        assert!(matches!(
            coordination.try_lock(),
            Err(TryLockError::WouldBlock)
        ));
        owner.unlock().unwrap(); // Model the writer releasing the lock under shared coordination.
        let guard = pending.wait(Duration::ZERO).unwrap();
        coordination.try_lock().unwrap();
        let other = File::create(dir.join(format!("{OTHER}.lock"))).unwrap();
        other.try_lock().unwrap();
        let next = open_lock(&dir.join(format!("{ID}.lock"))).unwrap();
        assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));
        guard.unlock().unwrap();
        next.try_lock().unwrap();
    }

    #[test]
    fn replaced_lock_or_missing_coordination_cannot_authorize_export() {
        let (home, dir, owner) = fixture();
        let pending = PendingCheckpoint::open(home.path(), ID).unwrap();
        let path = dir.join(format!("{ID}.lock"));
        fs::rename(&path, dir.join("old")).unwrap();
        File::create(path).unwrap();
        owner.unlock().unwrap();
        assert!(pending.wait(Duration::ZERO).is_err());
        fs::remove_file(dir.join(".coordination.lock")).unwrap();
        assert!(PendingCheckpoint::open(home.path(), ID).is_err());
    }
}
