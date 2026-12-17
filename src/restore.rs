use crate::intent::Agent;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const VERSION: u32 = 1;
pub const SPLIT_RATIO_SCALE: u16 = 10_000;

pub fn default_split_ratio() -> u16 {
    5_000
}

fn equal_split(ratio: &u16) -> bool {
    *ratio == default_split_ratio()
}

fn default_background_agents() -> bool {
    true
}

const MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024;
const SNAPSHOT_FILE: &str = "workspace.json";
const BACKUP_FILE: &str = "workspace.json.bak";
const HANDOFF_FILE: &str = "workspace-native-handoff.json";
const PRE_HANDOFF_BACKUP: &str = "workspace.pre-native-handoff.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub version: u32,
    pub projects: Vec<SavedProject>,
    pub active_project: usize,
    pub native_keys: bool,
    // Older versions persisted the dimensions of retired panels.
    #[serde(default, skip_serializing)]
    pub overview_sidebar: serde::de::IgnoredAny,
    #[serde(default, skip_serializing)]
    pub overview_sizes: serde::de::IgnoredAny,
    /// Saved under a retired panel's name. Versions since its removal skip whatever that field
    /// holds, but reject a snapshot with a field they do not know.
    #[serde(
        default,
        rename = "resource_width",
        deserialize_with = "saved_sidebar",
        skip_serializing_if = "SavedSidebar::is_default"
    )]
    pub sidebar: SavedSidebar,
    // Keep the wire name readable by existing installations that reject unknown fields.
    #[serde(default = "default_background_agents", rename = "agent_cpu_limited")]
    pub background_agents: bool,
    // Accept old snapshots and handoff markers while keeping obsolete percentages off disk.
    #[serde(default, skip_serializing, rename = "agent_cpu_percent")]
    pub legacy_cpu_percent: serde::de::IgnoredAny,
}

/// How the list beside the terminals was left.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedSidebar {
    pub open: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<u16>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub by_activity: bool,
}

impl SavedSidebar {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The retired panel left a number here, which says nothing about this sidebar.
fn saved_sidebar<'de, D: serde::Deserializer<'de>>(value: D) -> Result<SavedSidebar, D::Error> {
    let value = serde_json::Value::deserialize(value)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedProject {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Ordinary terminal folders can also be inside a Git checkout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal_only: bool,
    pub workspaces: Vec<SavedWorkspace>,
    pub active: usize,
    pub secondary: Option<usize>,
    /// Independent secondary selection, only when both panes share the active workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_session: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tiled: bool,
    pub focus_secondary: bool,
    pub layout: SavedLayout,
    #[serde(default = "default_split_ratio")]
    pub split_ratio: u16,
    #[serde(default = "default_split_ratio", skip_serializing_if = "equal_split")]
    pub height_ratio: u16,
    #[serde(default, skip_serializing_if = "crate::tiles::GridSizes::is_empty")]
    pub grid_sizes: crate::tiles::GridSizes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedLayout {
    Full,
    Vertical,
    Horizontal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedWorkspace {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub path: PathBuf,
    pub source: Option<PathBuf>,
    pub sessions: Vec<SavedSession>,
    pub selected: usize,
    /// Persistent terminal pairs, including those outside the visible layout.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminal_splits: Vec<SavedTerminalSplit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedTerminalSplit {
    /// Index into the containing workspace's sessions.
    pub primary: usize,
    /// Index into the containing workspace's sessions.
    pub secondary: usize,
    pub layout: SavedLayout,
    pub split_ratio: u16,
    #[serde(default = "default_split_ratio", skip_serializing_if = "equal_split")]
    pub height_ratio: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedSession {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Actual launch directory when a foreground CLI was started elsewhere in a shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    pub kind: String,
    pub resume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
}

/// A pre-upgrade Crit process can only checkpoint a shell. The deployer may identify
/// its foreground conversation before restart and tie that evidence to this exact snapshot.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeHandoff {
    expected: Snapshot,
    project: usize,
    workspace: usize,
    session: usize,
    replacement: SavedSession,
}

impl NativeHandoff {
    fn read(path: &Path) -> Option<Self> {
        let file = open_state_file(path).ok()??;
        let meta = file.metadata().ok()?;
        let limit = MAX_SNAPSHOT_BYTES + 16 * 1024;
        if meta.mode() & 0o077 != 0 || meta.len() > limit {
            return None;
        }
        serde_json::from_reader(file.take(limit)).ok()
    }

    fn apply(self, snapshot: &mut Snapshot) -> bool {
        if self.expected != *snapshot
            || !matches!(
                self.replacement.kind.as_str(),
                "codex" | "claude" | "gemini"
            )
            || !self
                .replacement
                .resume
                .as_deref()
                .is_some_and(crate::native_chat::is_uuid)
            || !self
                .replacement
                .cwd
                .as_deref()
                .is_some_and(|cwd| valid_path(cwd).is_ok())
        {
            return false;
        }
        let Some(workspace) = snapshot
            .projects
            .get_mut(self.project)
            .and_then(|p| p.workspaces.get_mut(self.workspace))
        else {
            return false;
        };
        let mut candidates = workspace
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == "shell" && s.resume.is_none() && s.cwd.is_none());
        if candidates.next().map(|(index, _)| index) != Some(self.session)
            || candidates.next().is_some()
        {
            return false;
        }
        workspace.sessions[self.session] = self.replacement;
        true
    }
}

impl Snapshot {
    fn validate(&self) -> Result<()> {
        if self.version != VERSION {
            bail!(
                "unsupported workspace snapshot version {} (expected {VERSION})",
                self.version
            );
        }
        valid_selection(self.active_project, self.projects.len())
            .context("invalid active project index")?;
        for (project_index, project) in self.projects.iter().enumerate() {
            valid_label(project.label.as_deref())?;
            if project.split_ratio > SPLIT_RATIO_SCALE
                || project.height_ratio > SPLIT_RATIO_SCALE
                || !project.grid_sizes.valid()
            {
                bail!("project {project_index} has an out-of-range split ratio");
            }
            if project.workspaces.is_empty() {
                bail!("project {project_index} has no workspaces");
            }
            valid_selection(project.active, project.workspaces.len())
                .with_context(|| format!("invalid active workspace in project {project_index}"))?;
            if let Some(secondary) = project.secondary {
                valid_selection(secondary, project.workspaces.len()).with_context(|| {
                    format!("invalid secondary workspace in project {project_index}")
                })?;
                if secondary == project.active {
                    let workspace = &project.workspaces[secondary];
                    let Some(session) = project.secondary_session else {
                        bail!(
                            "project {project_index} has no secondary session for its shared workspace"
                        );
                    };
                    if session >= workspace.sessions.len() || session == workspace.selected {
                        bail!(
                            "project {project_index} has an invalid secondary session for its shared workspace"
                        );
                    }
                } else if project.secondary_session.is_some() {
                    bail!(
                        "project {project_index} has a secondary session for different workspaces"
                    );
                }
            }
            if project.secondary.is_none() && project.secondary_session.is_some() {
                bail!(
                    "project {project_index} has a secondary session without a secondary workspace"
                );
            }
            match project.layout {
                SavedLayout::Full
                    if project.secondary.is_some()
                        || project.secondary_session.is_some()
                        || project.focus_secondary =>
                {
                    bail!("project {project_index} has split state in a full layout");
                }
                SavedLayout::Vertical | SavedLayout::Horizontal if project.secondary.is_none() => {
                    bail!("project {project_index} has no secondary workspace for its split");
                }
                _ => {}
            }
            for (workspace_index, workspace) in project.workspaces.iter().enumerate() {
                let validate_workspace = || -> Result<()> {
                    valid_label(workspace.label.as_deref())?;
                    valid_path(&workspace.path).context("invalid workspace path")?;
                    if let Some(source) = &workspace.source {
                        valid_path(source).context("invalid source checkout path")?;
                    }
                    valid_selection(workspace.selected, workspace.sessions.len())
                        .context("invalid selected session index")?;
                    if !workspace.terminal_splits.is_empty() {
                        let mut paired_sessions = vec![false; workspace.sessions.len()];
                        for (split_index, split) in workspace.terminal_splits.iter().enumerate() {
                            if split.primary >= workspace.sessions.len()
                                || split.secondary >= workspace.sessions.len()
                                || split.primary == split.secondary
                            {
                                bail!("terminal split {split_index} has invalid session indices");
                            }
                            if paired_sessions[split.primary] || paired_sessions[split.secondary] {
                                bail!(
                                    "terminal split {split_index} reuses a session from another pair"
                                );
                            }
                            if split.layout == SavedLayout::Full {
                                bail!("terminal split {split_index} has a full layout");
                            }
                            if split.split_ratio > SPLIT_RATIO_SCALE
                                || split.height_ratio > SPLIT_RATIO_SCALE
                            {
                                bail!(
                                    "terminal split {split_index} has an out-of-range split ratio"
                                );
                            }
                            paired_sessions[split.primary] = true;
                            paired_sessions[split.secondary] = true;
                        }
                    }
                    for (session_index, session) in workspace.sessions.iter().enumerate() {
                        valid_label(session.label.as_deref())?;
                        if let Some(job) = &session.job
                            && !crate::link::JobId::valid(job)
                        {
                            bail!("session {session_index} has an invalid Crit job ID");
                        }
                        if let Some(cwd) = &session.cwd {
                            valid_path(cwd).context("invalid agent launch directory")?;
                        }
                        match Agent::from_kind(&session.kind) {
                            Some(Agent::Omp | Agent::OpenCode) => {}
                            Some(Agent::Codex | Agent::Claude | Agent::Gemini)
                                if session
                                    .resume
                                    .as_deref()
                                    .is_none_or(crate::native_chat::is_uuid) => {}
                            Some(_) if session.resume.is_none() => {}
                            Some(agent) => bail!(
                                "{} session {session_index} has a resume identity",
                                agent.as_str()
                            ),
                            None => bail!(
                                "session {session_index} has unknown kind {:?}",
                                session.kind
                            ),
                        }
                        if let Some(resume) = &session.resume
                            && (resume.trim().is_empty() || resume.contains('\0'))
                        {
                            bail!("session {session_index} has an invalid resume identity");
                        }
                    }
                    Ok(())
                };
                validate_workspace().with_context(|| {
                    format!("invalid workspace {workspace_index} in project {project_index}")
                })?;
            }
        }
        Ok(())
    }
}

fn valid_label(label: Option<&str>) -> Result<()> {
    if label.is_some_and(|s| s.trim().is_empty() || s.len() > 96 || s.chars().any(char::is_control))
    {
        bail!("invalid workspace display label");
    }
    Ok(())
}

fn valid_selection(selected: usize, count: usize) -> Result<()> {
    if (count == 0 && selected != 0) || (count != 0 && selected >= count) {
        bail!("index {selected} is out of range for {count} entries");
    }
    Ok(())
}

fn valid_path(path: &Path) -> Result<()> {
    if !path.is_absolute() || path.as_os_str().as_bytes().contains(&0) {
        bail!("path must be absolute and contain no NUL bytes");
    }
    Ok(())
}

/// Downcast an `open` error to this type to distinguish another running owner.
#[derive(Debug)]
pub struct Busy {
    directory: PathBuf,
}

impl fmt::Display for Busy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "another Crit instance owns workspace state in {}",
            self.directory.display()
        )
    }
}

impl std::error::Error for Busy {}

/// Owns the advisory lock until dropped. The lock file is never removed: removing
/// it would let another process lock a different inode at the same pathname.
#[derive(Debug)]
pub struct Store {
    directory: PathBuf,
    directory_file: File,
    lock: File,
}

impl Drop for Store {
    fn drop(&mut self) {
        // A concurrently spawned PTY child can hold this open-file description
        // until exec closes its inherited descriptors. Release ownership now,
        // rather than waiting for every inherited copy of the descriptor.
        unsafe {
            libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

impl Store {
    pub fn open() -> Result<Self> {
        Self::open_in(state_directory()?)
    }

    /// Give a closing window a short chance to finish its checkpoint. A concurrent window
    /// can still open and work independently if the original window keeps the lock.
    pub fn open_for_window() -> Result<Option<Self>> {
        Self::open_window_in(&state_directory()?)
    }

    fn open_window_in(directory: &Path) -> Result<Option<Self>> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
        loop {
            match Self::open_in(directory) {
                Ok(store) => return Ok(Some(store)),
                Err(error) if error.is::<Busy>() => {
                    if std::time::Instant::now() >= deadline {
                        return Ok(None);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Uses this exact directory, without reading or changing global environment.
    pub fn open_in(directory: impl AsRef<Path>) -> Result<Self> {
        let directory = directory.as_ref();
        let directory_file = private_directory(directory)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(directory.join("workspace.lock"))
            .context("opening workspace state lock")?;
        private_regular_file(&lock).context("invalid workspace state lock")?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Err(Busy {
                    directory: directory.to_path_buf(),
                }
                .into());
            }
            return Err(error).context("locking workspace state");
        }
        lock.set_permissions(fs::Permissions::from_mode(0o600))
            .context("making workspace state lock private")?;
        Ok(Self {
            directory: directory.to_path_buf(),
            directory_file,
            lock,
        })
    }

    /// A load error never modifies snapshot bytes. The caller must disable saving
    /// after failed recovery rather than overwrite the unreadable snapshot.
    pub fn load(&self) -> Result<Option<Snapshot>> {
        let Some(file) = open_state_file(&self.directory.join(SNAPSHOT_FILE))? else {
            return Ok(None);
        };
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .context("making workspace snapshot private")?;
        let mut snapshot = read_snapshot(&file)?;
        let path = self.directory.join(HANDOFF_FILE);
        if let Some(handoff) = NativeHandoff::read(&path) {
            if handoff.apply(&mut snapshot) {
                // Preserve the original bytes (including legacy fields and formatting).
                let mut file = file;
                file.rewind()?;
                self.write_file(PRE_HANDOFF_BACKUP, |writer| {
                    io::copy(&mut file, writer).context("backing up the original workspace")?;
                    Ok(())
                })?;
                self.save(&snapshot)?;
                // A crash here leaves the new snapshot and the marker: on the next
                // load their mismatch retires the marker without applying it again.
                if fs::remove_file(&path).is_ok() {
                    let _ = self.directory_file.sync_all();
                }
            } else {
                // A later coincidentally identical layout must never revive stale evidence.
                // Keep the mismatched handoff for inspection without disturbing the workspace.
                let _ = fs::rename(&path, path.with_extension("json.stale"));
            }
        }
        Ok(Some(snapshot))
    }

    pub fn save(&self, snapshot: &Snapshot) -> Result<()> {
        self.write(snapshot, SNAPSHOT_FILE)
    }

    /// Keeps `snapshot` as `workspace.json.bak` beside the live file, validated and
    /// written as privately and atomically as `save`, so a restore that leaves items
    /// out can replace `workspace.json` without losing them. Returns the backup's path.
    pub fn back_up(&self, snapshot: &Snapshot) -> Result<PathBuf> {
        self.write(snapshot, BACKUP_FILE)?;
        Ok(self.directory.join(BACKUP_FILE))
    }

    fn write(&self, snapshot: &Snapshot, name: &str) -> Result<()> {
        snapshot
            .validate()
            .context("validating workspace snapshot")?;
        self.write_file(name, |writer| {
            serde_json::to_writer(writer, snapshot).context("encoding workspace snapshot")
        })
    }

    fn write_file(
        &self,
        name: &str,
        encode: impl FnOnce(&mut BufWriter<&mut File>) -> Result<()>,
    ) -> Result<()> {
        let mut temporary = tempfile::Builder::new()
            .prefix(".workspace-")
            .tempfile_in(&self.directory)
            .context("creating temporary workspace snapshot")?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .context("making temporary workspace snapshot private")?;
        {
            let mut writer = BufWriter::new(temporary.as_file_mut());
            encode(&mut writer)?;
            writer.flush().context("writing workspace snapshot")?;
        }
        if temporary.as_file().metadata()?.len() > MAX_SNAPSHOT_BYTES {
            bail!("workspace snapshot exceeds the {MAX_SNAPSHOT_BYTES}-byte limit");
        }
        temporary
            .as_file()
            .sync_all()
            .context("syncing temporary workspace snapshot")?;
        temporary
            .persist(self.directory.join(name))
            .context("replacing workspace snapshot")?;
        // Rename is the commit point. A directory-sync error means the complete
        // new snapshot is visible, but its survival across power loss is unknown.
        self.directory_file
            .sync_all()
            .context("snapshot replaced, but syncing its directory failed")?;
        Ok(())
    }
}

/// Open the private profile directory, creating it on first use.
pub(crate) fn private_directory(directory: &Path) -> Result<File> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .with_context(|| format!("creating workspace state directory {}", directory.display()))?;
    let directory_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(directory)
        .with_context(|| format!("opening workspace state directory {}", directory.display()))?;
    if directory_file.metadata()?.uid() != unsafe { libc::geteuid() } {
        bail!("workspace state directory is not owned by the current user");
    }
    directory_file
        .set_permissions(fs::Permissions::from_mode(0o700))
        .context("making workspace state directory private")?;
    Ok(directory_file)
}

/// The workspace state directory, `$XDG_STATE_HOME/crit`, else `~/.local/state/crit`.
pub(crate) fn state_directory() -> Result<PathBuf> {
    // The XDG spec says a relative XDG_STATE_HOME is invalid and must be ignored, as
    // `compose::manifest` does; the Compose state and this store then share one base.
    let base = match std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        Some(base) => base,
        None => PathBuf::from(
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .context("neither XDG_STATE_HOME nor HOME is set for workspace state")?,
        )
        .join(".local/state"),
    };
    if !base.is_absolute() {
        bail!("workspace state base directory must be absolute");
    }
    Ok(base.join("crit"))
}

/// The saved workspace as it is on disk, read without the lock that a running window holds
/// and without changing anything, for commands that only need to know what it names. `None`
/// when there is none.
pub fn peek() -> Result<Option<Snapshot>> {
    peek_in(&state_directory()?)
}

/// `peek` in this exact state directory.
fn peek_in(directory: &Path) -> Result<Option<Snapshot>> {
    match open_state_file(&directory.join(SNAPSHOT_FILE))? {
        Some(file) => read_snapshot(&file).map(Some),
        None => Ok(None),
    }
}

/// An owner-private profile file; missing files have no saved state.
pub(crate) fn open_state_file(path: &Path) -> Result<Option<File>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("opening state file {}", path.display()));
        }
    };
    private_regular_file(&file)
        .with_context(|| format!("invalid state file {}", path.display()))?;
    Ok(Some(file))
}

/// The snapshot `file` holds, validated.
fn read_snapshot(file: &File) -> Result<Snapshot> {
    let length = file.metadata()?.len();
    if length > MAX_SNAPSHOT_BYTES {
        bail!("workspace snapshot exceeds the {MAX_SNAPSHOT_BYTES}-byte limit");
    }
    let mut bytes = Vec::with_capacity(length as usize);
    file.take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("reading workspace snapshot")?;
    if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        bail!("workspace snapshot exceeds the {MAX_SNAPSHOT_BYTES}-byte limit");
    }
    let snapshot: Snapshot =
        serde_json::from_slice(&bytes).context("decoding workspace snapshot")?;
    snapshot
        .validate()
        .context("validating workspace snapshot")?;
    Ok(snapshot)
}

fn private_regular_file(file: &File) -> Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() } || metadata.nlink() != 1
    {
        bail!("state must be a regular, singly linked file owned by the current user");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    fn snapshot() -> Snapshot {
        Snapshot {
            version: VERSION,
            projects: vec![
                SavedProject {
                    label: None,
                    terminal_only: false,
                    workspaces: vec![
                        SavedWorkspace {
                            label: None,
                            path: "/missing/project/first".into(),
                            source: Some("/missing/project/source".into()),
                            sessions: vec![
                                SavedSession {
                                    job: None,
                                    label: None,
                                    cwd: None,
                                    kind: "omp".into(),
                                    resume: Some("/missing/chats/first.jsonl".into()),
                                },
                                SavedSession {
                                    job: None,
                                    label: None,
                                    cwd: None,
                                    kind: "omp".into(),
                                    resume: Some("/missing/chats/second.jsonl".into()),
                                },
                                SavedSession {
                                    job: None,
                                    label: None,
                                    cwd: None,
                                    kind: "shell".into(),
                                    resume: None,
                                },
                            ],
                            selected: 1,
                            terminal_splits: vec![],
                        },
                        SavedWorkspace {
                            label: None,
                            path: "/missing/project/second".into(),
                            source: None,
                            sessions: vec![
                                SavedSession {
                                    job: None,
                                    label: None,
                                    cwd: None,
                                    kind: "opencode".into(),
                                    resume: Some("ses_distinct_chat".into()),
                                },
                                SavedSession {
                                    job: None,
                                    label: None,
                                    cwd: None,
                                    kind: "omp".into(),
                                    resume: None,
                                },
                            ],
                            selected: 0,
                            terminal_splits: vec![],
                        },
                    ],
                    active: 0,
                    secondary: Some(1),
                    secondary_session: None,
                    tiled: false,
                    focus_secondary: true,
                    layout: SavedLayout::Vertical,
                    split_ratio: default_split_ratio(),
                    height_ratio: default_split_ratio(),
                    grid_sizes: Default::default(),
                },
                SavedProject {
                    label: None,
                    terminal_only: false,
                    workspaces: vec![SavedWorkspace {
                        label: None,
                        path: "/missing/other-project".into(),
                        source: None,
                        sessions: vec![],
                        selected: 0,
                        terminal_splits: vec![],
                    }],
                    active: 0,
                    secondary: None,
                    secondary_session: None,
                    tiled: false,
                    focus_secondary: false,
                    layout: SavedLayout::Full,
                    split_ratio: default_split_ratio(),
                    height_ratio: default_split_ratio(),
                    grid_sizes: Default::default(),
                },
            ],
            active_project: 1,
            native_keys: true,
            overview_sidebar: Default::default(),
            overview_sizes: Default::default(),
            sidebar: Default::default(),
            background_agents: false,
            legacy_cpu_percent: Default::default(),
        }
    }

    #[test]
    fn roundtrip_preserves_chat_identity_order_and_empty_workspaces() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        assert_eq!(store.load().unwrap(), None);
        let expected = snapshot();
        store.save(&expected).unwrap();
        drop(store);
        let reopened = Store::open_in(directory.path()).unwrap();
        assert_eq!(reopened.load().unwrap(), Some(expected));
        let empty = Snapshot {
            version: VERSION,
            projects: vec![],
            active_project: 0,
            native_keys: false,
            overview_sidebar: Default::default(),
            overview_sizes: Default::default(),
            sidebar: Default::default(),
            background_agents: true,
            legacy_cpu_percent: Default::default(),
        };
        reopened.save(&empty).unwrap();
        assert_eq!(reopened.load().unwrap(), Some(empty));
    }

    #[test]
    fn legacy_snapshot_restores_without_retired_panels_or_cpu_quotas() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path()).unwrap();
        let expected = snapshot();
        let mut legacy = serde_json::to_value(&expected).unwrap();
        assert_eq!(legacy["agent_cpu_limited"], false);
        legacy["agent_cpu_percent"] = 30.into();
        legacy["overview_sidebar"] = true.into();
        legacy["overview_sizes"] = serde_json::json!({"sidebar": 32, "tools": 24});
        legacy["resource_width"] = 50.into();
        fs::write(dir.path().join(SNAPSHOT_FILE), legacy.to_string()).unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded, expected);
        store.save(&loaded).unwrap();
        let fresh: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join(SNAPSHOT_FILE)).unwrap()).unwrap();
        assert_eq!(fresh["agent_cpu_limited"], false);
        for retired in [
            "overview_sidebar",
            "overview_sizes",
            "resource_width",
            "agent_cpu_percent",
        ] {
            assert!(fresh.get(retired).is_none());
        }
        assert!(fresh.get("background_agents").is_none());
        let mut old = legacy.as_object().unwrap().clone();
        old.remove("agent_cpu_limited");
        assert!(
            serde_json::from_value::<Snapshot>(old.into())
                .unwrap()
                .background_agents
        );
    }

    #[test]
    fn legacy_snapshots_load_with_equal_split_ratios() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let expected = snapshot();
        let mut legacy = serde_json::to_value(&expected).unwrap();
        assert!(
            legacy["projects"]
                .as_array()
                .unwrap()
                .iter()
                .all(|project| project.get("secondary_session").is_none())
        );
        for project in legacy["projects"].as_array_mut().unwrap() {
            project.as_object_mut().unwrap().remove("split_ratio");
            project.as_object_mut().unwrap().remove("secondary_session");
        }
        fs::write(
            directory.path().join(SNAPSHOT_FILE),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert!(
            loaded
                .projects
                .iter()
                .all(|project| project.split_ratio == 5_000)
        );
        assert_eq!(loaded, expected);
    }

    #[test]
    fn legacy_snapshots_load_without_terminal_splits() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let expected = snapshot();
        let legacy = serde_json::to_value(&expected).unwrap();
        for project in legacy["projects"].as_array().unwrap() {
            for workspace in project["workspaces"].as_array().unwrap() {
                assert!(workspace.get("terminal_splits").is_none());
            }
        }
        fs::write(
            directory.path().join(SNAPSHOT_FILE),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        assert_eq!(store.load().unwrap(), Some(expected));
    }

    #[test]
    fn inactive_terminal_splits_roundtrip_layouts_ratios_and_session_indices() {
        let directory = tempfile::tempdir().unwrap();
        for layout in [SavedLayout::Vertical, SavedLayout::Horizontal] {
            for split_ratio in [3_750, 0, SPLIT_RATIO_SCALE] {
                let store = Store::open_in(directory.path()).unwrap();
                let mut expected = snapshot();
                expected.active_project = 0;
                let project = &mut expected.projects[0];
                project.secondary = None;
                project.focus_secondary = false;
                project.layout = SavedLayout::Full;
                let workspace = &mut project.workspaces[0];
                for _ in 0..2 {
                    workspace.sessions.push(SavedSession {
                        job: None,
                        label: None,
                        cwd: None,
                        kind: "shell".into(),
                        resume: None,
                    });
                }
                workspace.terminal_splits = vec![
                    SavedTerminalSplit {
                        primary: 2,
                        secondary: 0,
                        layout,
                        split_ratio,
                        height_ratio: 4_000,
                    },
                    SavedTerminalSplit {
                        primary: 4,
                        secondary: 3,
                        layout: SavedLayout::Horizontal,
                        split_ratio: 6_250,
                        height_ratio: 4_000,
                    },
                ];
                project.workspaces[1].terminal_splits = vec![SavedTerminalSplit {
                    primary: 1,
                    secondary: 0,
                    layout: SavedLayout::Vertical,
                    split_ratio: 4_250,
                    height_ratio: 4_000,
                }];
                store.save(&expected).unwrap();
                drop(store);
                let reopened = Store::open_in(directory.path()).unwrap();
                assert_eq!(reopened.load().unwrap(), Some(expected));
            }
        }
    }

    #[test]
    fn invalid_terminal_splits_are_rejected_without_overwriting() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let path = directory.path().join(SNAPSHOT_FILE);
        let mut valid = snapshot();
        let workspace = &mut valid.projects[0].workspaces[0];
        for _ in 0..2 {
            workspace.sessions.push(SavedSession {
                job: None,
                label: None,
                cwd: None,
                kind: "shell".into(),
                resume: None,
            });
        }
        workspace.terminal_splits = vec![
            SavedTerminalSplit {
                primary: 0,
                secondary: 2,
                layout: SavedLayout::Vertical,
                split_ratio: 3_750,
                height_ratio: 4_000,
            },
            SavedTerminalSplit {
                primary: 3,
                secondary: 4,
                layout: SavedLayout::Horizontal,
                split_ratio: 6_250,
                height_ratio: 4_000,
            },
        ];
        let mutations: &[fn(&mut SavedWorkspace)] = &[
            |w| w.terminal_splits[0].primary = w.sessions.len(),
            |w| w.terminal_splits[0].secondary = w.sessions.len(),
            |w| w.terminal_splits[0].secondary = w.terminal_splits[0].primary,
            |w| {
                w.sessions.clear();
                w.selected = 0;
            },
            |w| w.terminal_splits[0].layout = SavedLayout::Full,
            |w| w.terminal_splits[0].split_ratio = SPLIT_RATIO_SCALE + 1,
            |w| w.terminal_splits[0].height_ratio = SPLIT_RATIO_SCALE + 1,
            |w| w.terminal_splits[1].primary = w.terminal_splits[0].primary,
            |w| w.terminal_splits[1].primary = w.terminal_splits[0].secondary,
            |w| w.terminal_splits[1].secondary = w.terminal_splits[0].primary,
            |w| w.terminal_splits[1].secondary = w.terminal_splits[0].secondary,
        ];
        for mutate in mutations {
            store.save(&valid).unwrap();
            let before = fs::read(&path).unwrap();
            let mut invalid = valid.clone();
            mutate(&mut invalid.projects[0].workspaces[0]);
            assert!(store.save(&invalid).is_err(), "accepted {invalid:?}");
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(store.load().unwrap(), Some(valid.clone()));
            let invalid_bytes = serde_json::to_vec(&invalid).unwrap();
            fs::write(&path, &invalid_bytes).unwrap();
            assert!(store.load().is_err(), "loaded {invalid:?}");
            assert_eq!(fs::read(&path).unwrap(), invalid_bytes);
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn shared_workspace_splits_roundtrip_independent_selections_focus_and_ratio() {
        let directory = tempfile::tempdir().unwrap();
        for layout in [SavedLayout::Vertical, SavedLayout::Horizontal] {
            for focus_secondary in [false, true] {
                for (primary, secondary) in [(1, 2), (2, 0)] {
                    let store = Store::open_in(directory.path()).unwrap();
                    let mut expected = snapshot();
                    let project = &mut expected.projects[0];
                    project.secondary = Some(project.active);
                    project.secondary_session = Some(secondary);
                    project.workspaces[project.active].selected = primary;
                    project.focus_secondary = focus_secondary;
                    project.layout = layout;
                    project.split_ratio = 3_750;
                    expected.active_project = 0;
                    store.save(&expected).unwrap();
                    let serialized: serde_json::Value = serde_json::from_slice(
                        &fs::read(directory.path().join(SNAPSHOT_FILE)).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(
                        serialized["projects"][0]["secondary_session"],
                        serde_json::json!(secondary)
                    );
                    drop(store);
                    let reopened = Store::open_in(directory.path()).unwrap();
                    assert_eq!(reopened.load().unwrap(), Some(expected));
                }
            }
        }
    }

    #[test]
    fn invalid_shared_workspace_sessions_are_rejected_without_overwriting() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let path = directory.path().join(SNAPSHOT_FILE);
        let mut valid = snapshot();
        valid.projects[0].secondary = Some(0);
        valid.projects[0].secondary_session = Some(2);
        let mutations: &[fn(&mut SavedProject)] = &[
            |p| p.secondary_session = None,
            |p| p.secondary_session = Some(p.workspaces[p.active].selected),
            |p| p.secondary_session = Some(p.workspaces[p.active].sessions.len()),
            |p| {
                p.workspaces[p.active].sessions.clear();
                p.workspaces[p.active].selected = 0;
                p.secondary_session = Some(0);
            },
            |p| p.secondary = Some(1),
            |p| p.secondary = None,
            |p| p.layout = SavedLayout::Full,
            |p| {
                p.secondary = None;
                p.focus_secondary = false;
                p.layout = SavedLayout::Full;
            },
        ];
        for mutate in mutations {
            store.save(&valid).unwrap();
            let before = fs::read(&path).unwrap();
            let mut invalid = valid.clone();
            mutate(&mut invalid.projects[0]);
            assert!(store.save(&invalid).is_err(), "accepted {invalid:?}");
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(store.load().unwrap(), Some(valid.clone()));
            let invalid_bytes = serde_json::to_vec(&invalid).unwrap();
            fs::write(&path, &invalid_bytes).unwrap();
            assert!(store.load().is_err(), "loaded {invalid:?}");
            assert_eq!(fs::read(&path).unwrap(), invalid_bytes);
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn split_ratios_roundtrip_including_runtime_clamped_endpoints() {
        let directory = tempfile::tempdir().unwrap();
        for ratio in [3_750, 0, SPLIT_RATIO_SCALE] {
            let store = Store::open_in(directory.path()).unwrap();
            let mut expected = snapshot();
            expected.projects[0].split_ratio = ratio;
            expected.projects[0].height_ratio = SPLIT_RATIO_SCALE - ratio;
            expected.projects[0].grid_sizes = serde_json::from_str(
                r#"{"columns":{"3":[2500,6800]},"rows":{"4":[0,2750,10000]}}"#,
            )
            .unwrap();
            store.save(&expected).unwrap();
            drop(store);
            let reopened = Store::open_in(directory.path()).unwrap();
            assert_eq!(reopened.load().unwrap(), Some(expected));
        }
    }

    #[test]
    fn replacement_is_atomic_and_files_are_private() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let path = directory.path().join(SNAPSHOT_FILE);
        store.save(&snapshot()).unwrap();
        let before = fs::read(&path).unwrap();
        let mut original = File::open(&path).unwrap();
        let original_inode = original.metadata().unwrap().ino();
        let mut replacement = snapshot();
        replacement.projects[0].layout = SavedLayout::Horizontal;
        replacement.projects[0].workspaces[0].selected = 2;
        store.save(&replacement).unwrap();
        let mut original_bytes = Vec::new();
        original.read_to_end(&mut original_bytes).unwrap();
        assert_eq!(original_bytes, before);
        assert_ne!(fs::metadata(&path).unwrap().ino(), original_inode);
        assert_eq!(store.load().unwrap(), Some(replacement));
        for (path, mode) in [
            (directory.path().to_path_buf(), 0o700),
            (path, 0o600),
            (directory.path().join("workspace.lock"), 0o600),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn backup_keeps_a_private_copy_beside_the_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let expected = snapshot();
        let path = store.back_up(&expected).unwrap();
        assert_eq!(path, directory.path().join("workspace.json.bak"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let decoded: Snapshot = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(decoded, expected);
        // The live snapshot is untouched: there is still none to load.
        assert_eq!(store.load().unwrap(), None);
        let mut invalid = snapshot();
        invalid.version += 1;
        assert!(store.back_up(&invalid).is_err());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn window_reopens_saved_state_when_a_closing_owner_releases_it() {
        let directory = tempfile::tempdir().unwrap();
        let owner = Store::open_in(directory.path()).unwrap();
        owner.save(&snapshot()).unwrap();
        assert!(Store::open_window_in(directory.path()).unwrap().is_none());
        let closing = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(owner);
        });
        let reopened = Store::open_window_in(directory.path()).unwrap().unwrap();
        closing.join().unwrap();
        assert_eq!(reopened.load().unwrap(), Some(snapshot()));
    }

    #[test]
    fn lock_excludes_second_owner_and_releases_on_drop_without_changing_state() {
        let directory = tempfile::tempdir().unwrap();
        let owner = Store::open_in(directory.path()).unwrap();
        owner.save(&snapshot()).unwrap();
        let path = directory.path().join(SNAPSHOT_FILE);
        let before = fs::read(&path).unwrap();
        let error = Store::open_in(directory.path()).unwrap_err();
        assert!(error.downcast_ref::<Busy>().is_some(), "{error:#}");
        assert_eq!(fs::read(&path).unwrap(), before);
        let inherited = owner.lock.try_clone().unwrap();
        drop(owner);
        let next = Store::open_in(directory.path()).unwrap();
        assert_eq!(next.load().unwrap(), Some(snapshot()));
        drop(inherited);
        assert!(
            Store::open_in(directory.path())
                .unwrap_err()
                .downcast_ref::<Busy>()
                .is_some()
        );
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn peeking_reads_what_a_running_owner_saved_without_changing_it() {
        let directory = tempfile::tempdir().unwrap();
        let owner = Store::open_in(directory.path()).unwrap();
        assert_eq!(peek_in(directory.path()).unwrap(), None);
        owner.save(&snapshot()).unwrap();
        let path = directory.path().join(SNAPSHOT_FILE);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(peek_in(directory.path()).unwrap(), Some(snapshot()));
        // `load` would make it private again; a reader without the lock leaves it as it is.
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        fs::write(&path, b"{broken").unwrap();
        assert!(peek_in(directory.path()).is_err());
        drop(owner);
    }

    #[test]
    fn malformed_unsupported_and_unknown_schema_bytes_survive_open_and_load() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SNAPSHOT_FILE);
        let mut unsupported = serde_json::to_value(snapshot()).unwrap();
        unsupported["version"] = serde_json::json!(VERSION + 1);
        let mut unknown = serde_json::to_value(snapshot()).unwrap();
        unknown["projects"][0]["workspaces"][0]["chat_text"] = serde_json::json!("not metadata");
        let mut wrong_type = serde_json::to_value(snapshot()).unwrap();
        wrong_type["native_keys"] = serde_json::json!("yes");
        for bytes in [
            b"{broken".to_vec(),
            serde_json::to_vec(&unsupported).unwrap(),
            serde_json::to_vec(&unknown).unwrap(),
            serde_json::to_vec(&wrong_type).unwrap(),
        ] {
            fs::write(&path, &bytes).unwrap();
            let store = Store::open_in(directory.path()).unwrap();
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert!(store.load().is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    fn handoff_marker(directory: &Path, expected: &Snapshot) -> serde_json::Value {
        let agent = serde_json::json!({
            "kind": "codex", "cwd": "/selected/folder", "resume": "019d1234-4321-7345-b001-a234567890ab"
        });
        let marker = serde_json::json!({
            "expected": expected, "project": 0, "workspace": 0, "session": 2, "replacement": agent
        });
        let path = directory.join(HANDOFF_FILE);
        fs::write(&path, marker.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        marker
    }

    #[test]
    fn native_handoff_preserves_original_bytes_and_applies_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path()).unwrap();
        let expected = snapshot();
        let bytes = serde_json::to_vec_pretty(&expected).unwrap();
        fs::write(dir.path().join(SNAPSHOT_FILE), &bytes).unwrap();
        let marker = handoff_marker(dir.path(), &expected);
        let mut migrated = expected.clone();
        migrated.projects[0].workspaces[0].sessions[2] =
            serde_json::from_value(marker["replacement"].clone()).unwrap();
        assert_eq!(peek_in(dir.path()).unwrap().unwrap(), expected);
        assert_eq!(store.load().unwrap().unwrap(), migrated);
        assert_eq!(peek_in(dir.path()).unwrap().unwrap(), migrated);
        let backup = dir.path().join(PRE_HANDOFF_BACKUP);
        assert_eq!(fs::read(&backup).unwrap(), bytes);
        assert_eq!(fs::metadata(backup).unwrap().mode() & 0o777, 0o600);
        assert!(!dir.path().join(HANDOFF_FILE).exists());
        store.save(&expected).unwrap();
        assert_eq!(store.load().unwrap().unwrap(), expected);
    }

    #[test]
    fn native_handoff_never_resurrects_changed_or_ambiguous_panes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path()).unwrap();
        let expected = snapshot();
        let mut changed = expected.clone();
        changed.native_keys = !changed.native_keys;
        store.save(&changed).unwrap();
        handoff_marker(dir.path(), &expected);
        assert_eq!(store.load().unwrap().unwrap(), changed);
        store.save(&expected).unwrap();
        assert_eq!(store.load().unwrap().unwrap(), expected);

        let mut ambiguous = expected.clone();
        let shell = ambiguous.projects[0].workspaces[0].sessions[2].clone();
        ambiguous.projects[0].workspaces[0].sessions.push(shell);
        store.save(&ambiguous).unwrap();
        handoff_marker(dir.path(), &ambiguous);
        assert_eq!(store.load().unwrap().unwrap(), ambiguous);
        assert!(!dir.path().join(PRE_HANDOFF_BACKUP).exists());

        store.save(&expected).unwrap();
        let path = dir.path().join(HANDOFF_FILE);
        for (field, bad) in [
            ("resume", "latest"),
            ("kind", "shell"),
            ("cwd", "./relative"),
        ] {
            let mut marker = handoff_marker(dir.path(), &expected);
            marker["replacement"][field] = bad.into();
            fs::write(&path, marker.to_string()).unwrap();
            assert_eq!(store.load().unwrap().unwrap(), expected);
        }
        handoff_marker(dir.path(), &expected);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(store.load().unwrap().unwrap(), expected);
        assert!(!dir.path().join(PRE_HANDOFF_BACKUP).exists());
    }

    #[test]
    fn native_handoff_can_retry_after_a_failed_backup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path()).unwrap();
        let expected = snapshot();
        store.save(&expected).unwrap();
        handoff_marker(dir.path(), &expected);
        let backup = dir.path().join(PRE_HANDOFF_BACKUP);
        fs::create_dir(&backup).unwrap();
        assert!(store.load().is_err());
        assert_eq!(peek_in(dir.path()).unwrap().unwrap(), expected);
        assert!(dir.path().join(HANDOFF_FILE).exists());
        fs::remove_dir(backup).unwrap();
        assert_ne!(store.load().unwrap().unwrap(), expected);
    }

    #[test]
    fn saved_job_identity_is_optional_but_must_be_lowercase_hex() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let mut saved = snapshot();
        store.save(&saved).unwrap();
        let bytes = std::fs::read(directory.path().join(SNAPSHOT_FILE)).unwrap();
        assert!(!String::from_utf8(bytes).unwrap().contains("\"job\""));
        assert_eq!(store.load().unwrap(), Some(saved.clone()));

        saved.projects[0].workspaces[0].sessions[0].job =
            Some("0123456789abcdef0123456789abcdef".into());
        store.save(&saved).unwrap();
        assert_eq!(store.load().unwrap(), Some(saved.clone()));
        saved.projects[0].workspaces[0].sessions[0].job =
            Some("0123456789ABCDEF0123456789ABCDEF".into());
        let error = store.save(&saved).unwrap_err();
        assert!(format!("{error:#}").contains("invalid Crit job ID"));
        assert_eq!(
            store.load().unwrap().unwrap().projects[0].workspaces[0].sessions[0]
                .job
                .as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn native_agent_panes_round_trip_with_or_without_an_exact_chat() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let mut saved = snapshot();
        for kind in ["codex", "claude", "gemini"] {
            saved.projects[0].workspaces[0].sessions[0] = SavedSession {
                job: None,
                label: None,
                cwd: None,
                kind: kind.into(),
                resume: None,
            };
            store.save(&saved).unwrap();
            assert_eq!(store.load().unwrap(), Some(saved.clone()));
            saved.projects[0].workspaces[0].sessions[0].resume =
                Some("019d1234-4321-7345-b001-a234567890ab".into());
            store.save(&saved).unwrap();
            assert_eq!(store.load().unwrap(), Some(saved.clone()));
            saved.projects[0].workspaces[0].sessions[0].resume = Some("other chat".into());
            assert!(store.save(&saved).is_err());
        }
    }

    #[test]
    fn invalid_indices_layout_ratios_paths_and_sessions_are_rejected_without_overwriting() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let path = directory.path().join(SNAPSHOT_FILE);
        let mutations: &[fn(&mut Snapshot)] = &[
            |s| s.version += 1,
            |s| s.active_project = s.projects.len(),
            |s| {
                s.projects.clear();
                s.active_project = 1;
            },
            |s| s.projects[0].workspaces.clear(),
            |s| s.projects[0].active = 2,
            |s| s.projects[0].secondary = Some(2),
            |s| s.projects[0].secondary = Some(0),
            |s| s.projects[0].secondary = None,
            |s| s.projects[0].layout = SavedLayout::Full,
            |s| s.projects[1].focus_secondary = true,
            |s| s.projects[0].split_ratio = SPLIT_RATIO_SCALE + 1,
            |s| s.projects[0].height_ratio = SPLIT_RATIO_SCALE + 1,
            |s| {
                s.projects[0].grid_sizes =
                    serde_json::from_str(r#"{"rows":{"3":[9500,1000]}}"#).unwrap()
            },
            |s| s.projects[0].workspaces[0].selected = 3,
            |s| s.projects[1].workspaces[0].selected = 1,
            |s| s.projects[0].workspaces[0].path = "relative".into(),
            |s| s.projects[0].workspaces[0].source = Some("relative".into()),
            |s| s.projects[0].workspaces[0].path = "/nul\0path".into(),
            |s| s.projects[0].workspaces[0].sessions[0].kind = "other".into(),
            |s| s.projects[0].workspaces[0].sessions[2].resume = Some("not-a-shell-chat".into()),
            |s| s.projects[0].workspaces[0].sessions[0].resume = Some(" ".into()),
            |s| s.projects[0].workspaces[0].sessions[0].resume = Some("nul\0identity".into()),
        ];
        for mutate in mutations {
            store.save(&snapshot()).unwrap();
            let before = fs::read(&path).unwrap();
            let mut invalid = snapshot();
            mutate(&mut invalid);
            assert!(store.save(&invalid).is_err(), "accepted {invalid:?}");
            assert_eq!(fs::read(&path).unwrap(), before);
            let invalid_bytes = serde_json::to_vec(&invalid).unwrap();
            fs::write(&path, &invalid_bytes).unwrap();
            assert!(store.load().is_err(), "loaded {invalid:?}");
            assert_eq!(fs::read(&path).unwrap(), invalid_bytes);
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn serialization_and_size_errors_leave_previous_snapshot_and_remove_temporaries() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open_in(directory.path()).unwrap();
        let path = directory.path().join(SNAPSHOT_FILE);
        store.save(&snapshot()).unwrap();
        let before = fs::read(&path).unwrap();
        let mut invalid = snapshot();
        invalid.projects[0].workspaces[0].path =
            PathBuf::from(OsString::from_vec(b"/invalid-utf8-\xff".to_vec()));
        assert!(store.save(&invalid).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        let mut oversized = snapshot();
        oversized.projects[0].workspaces[0].sessions[0].resume =
            Some("a".repeat(MAX_SNAPSHOT_BYTES as usize));
        assert!(store.save(&oversized).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);

        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_SNAPSHOT_BYTES + 1).unwrap();
        let oversized_bytes = fs::read(&path).unwrap();
        assert!(store.load().is_err());
        assert_eq!(fs::read(&path).unwrap(), oversized_bytes);
    }
}
