//! Demand-started, project-exclusive checking turns. Persistent views are observations,
//! never authority: the inherited project flock is held until cleanup has completed.
use crate::{compose, worktree};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Owner {
    pub window: u32,
    pub session: u64,
    pub pid: u32,
    pub start: u64,
    pub window_start: u64,
}
#[cfg(target_os = "linux")]
fn start(pid: u32) -> Result<u64> {
    let stat = crate::terminal::process_stat(pid)?;
    ensure!(!stat.zombie, "process has exited");
    Ok(stat.start)
}
#[cfg(target_os = "linux")]
impl Owner {
    pub fn session(pid: u32, session: u64) -> Result<Self> {
        let window = std::process::id();
        Ok(Self {
            window,
            session,
            pid,
            start: start(pid)?,
            window_start: start(window)?,
        })
    }
    pub fn from_env() -> Result<Self> {
        let env = |key: &str| std::env::var(key).ok();
        let window = env("CRIT_WINDOW_PID")
            .map(|v| v.parse())
            .transpose()?
            .unwrap_or_else(|| unsafe { libc::getppid() as u32 });
        let pid = env("CRIT_PANE_PID")
            .or_else(|| env("CRIT_AGENT_PID"))
            .map(|v| v.parse())
            .transpose()?
            .unwrap_or(window);
        Ok(Self {
            window,
            pid,
            session: env("CRIT_SESSION")
                .map(|v| v.parse())
                .transpose()?
                .unwrap_or(0),
            start: start(pid)?,
            window_start: start(window)?,
        })
    }
    fn same(&self, other: &Self) -> bool {
        self.window == other.window
            && self.window_start == other.window_start
            && self.session == other.session
    }
    #[cfg(test)]
    fn alive(&self) -> bool {
        start(self.pid).ok() == Some(self.start)
            && start(self.window).ok() == Some(self.window_start)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub owner: Owner,
    pub worktree: PathBuf,
    pub branch: String,
    pub revision: String,
    pub automatic: bool,
    /// When this pane last requested the turn, on Linux's shared monotonic clock.
    #[serde(default)]
    pub requested_at: u64,
}
#[cfg(target_os = "linux")]
impl Entry {
    fn cancellable_by(&self, request: &Entry) -> bool {
        self.owner.same(&request.owner)
            && (!request.automatic || (self.automatic && self.requested_at <= request.requested_at))
    }
}

pub fn monotonic_nanos() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_MONOTONIC is always available on Linux.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    #[default]
    Stopped,
    Queued,
    Starting,
    Active,
    Stopping,
    Blocked,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct View {
    pub project: PathBuf,
    pub phase: Phase,
    pub active: Option<Entry>,
    pub queue: Vec<Entry>,
    pub environment: Option<compose::Environment>,
    pub error: Option<String>,
}
fn root() -> Result<PathBuf> {
    let path = crate::restore::state_directory()?.join("checks");
    fs::create_dir_all(&path)?;
    let m = fs::symlink_metadata(&path)?;
    ensure!(
        m.is_dir() && !m.file_type().is_symlink() && m.uid() == unsafe { libc::geteuid() },
        "unsafe checks state directory"
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    Ok(path)
}
fn load(dir: &Path) -> Result<Option<View>> {
    match fs::read(dir.join("view.json")) {
        Ok(v) => Ok(Some(serde_json::from_slice(&v)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn lock(path: &Path, nonblock: bool) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    ensure!(
        unsafe {
            libc::flock(
                f.as_raw_fd(),
                libc::LOCK_EX | if nonblock { libc::LOCK_NB } else { 0 },
            )
        } == 0,
        "project lifecycle is busy or cleanup is uncertain"
    );
    Ok(f)
}
pub fn removal_guard(repository: &worktree::Repository, t: &worktree::Worktree) -> Result<File> {
    let dir = root()?.join(compose::project_id(repository));
    let lock_path = compose::project_lock_path(repository)?;
    let guard = lock(&lock_path, true)?;
    if let Some(v) = load(&dir)? {
        ensure!(
            !matches!(v.phase, Phase::Blocked | Phase::Starting | Phase::Stopping)
                && !v
                    .active
                    .iter()
                    .chain(v.queue.iter())
                    .any(|e| e.worktree == t.path),
            "release/cancel the project checking turn before deleting this worktree; cleanup must be certain"
        );
    }
    let legacy = root()?
        .parent()
        .context("checks state parent missing")?
        .join("environments");
    let trees = worktree::list(repository)?;
    let manifest = lock_path.with_file_name("compose.json").is_file();
    if manifest
        || trees.iter().any(|tree| {
            compose::has_config(tree) || legacy.join(&tree.id).join("compose.json").is_file()
        })
    {
        compose::preflight(repository)?;
        if manifest {
            ensure!(
                compose::project_status(repository)?.services.is_empty(),
                "managed checking resources still exist; reconcile/release them before deleting this checkout"
            );
        }
    }
    Ok(guard)
}

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(not(target_os = "linux"))]
mod unavailable {
    use super::*;
    use std::ffi::OsString;

    pub const UNAVAILABLE: &str =
        "The project-exclusive checking coordinator is unavailable on macOS.";

    fn unavailable<T>() -> Result<T> {
        anyhow::bail!("{UNAVAILABLE}")
    }

    impl Owner {
        pub fn session(_pid: u32, _session: u64) -> Result<Self> {
            unavailable()
        }
    }

    pub fn cli(_args: &[OsString], _repo: &Path) -> Result<()> {
        unavailable()
    }

    pub fn internal(_args: &[OsString]) -> Result<()> {
        unavailable()
    }

    pub fn enqueue(_path: &Path, _owner: Owner) -> Result<View> {
        unavailable()
    }

    pub fn release(_path: &Path, _owner: &Owner) -> Result<View> {
        unavailable()
    }

    pub fn restart(_path: &Path, _owner: &Owner) -> Result<View> {
        unavailable()
    }

    pub fn status(_path: &Path) -> Result<Option<View>> {
        unavailable()
    }
}

#[cfg(not(target_os = "linux"))]
pub use unavailable::*;
