//! Copies a checkout's commits and uncommitted changes into a peer's linked checkout.
//!
//! The end that holds the snapshot runs `git upload-pack`, which shows that snapshot and
//! nothing else of the repository; the other end fetches it. Only the peer that paired with a
//! command can open a connection, so the other peer offers its snapshot over the status
//! session and the first one pulls it.

use super::{
    DeviceId, RequestId, SnapshotId, ownership, printable,
    projects::{self, Project, ProjectKey},
    protocol::{Timing, VERSION},
    store::{Config, Dirs, Offer, Peer, flock, open_lock, read_json, write_json},
    transport::{DialChild, MAX_LINE, Stream, ready},
};
use crate::worktree::{self, checked, git};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Landing a fetched snapshot creates at most one checkout.
const LANDING: Duration = Duration::from_secs(120);
/// How long an offered snapshot waits for the peer to pull and land it.
const ANSWER: Duration = Duration::from_secs(60);
const MAX_PULLS: usize = 4;
const MAX_TEXT: usize = 512;
const READY: &[u8] = b"{\"type\":\"ready\"}\n";
pub(super) const NOT_LINKED: &str =
    "the project is not linked on that device; run crit link project in its checkout there";

/// The files of one chat.
type ChatFiles = Vec<(String, Vec<u8>)>;
/// A chat's own files, with what it spilled and the images it shows.
const MAX_CHAT_FILES: usize = 1 << 15;
/// The line that lists a chat's files.
const MAX_CHAT_INDEX: usize = 1 << 20;
/// What an agent's chat may weigh on the wire.
const MAX_CHAT: u64 = 600 << 20;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Outcome {
    Landed {
        path: String,
        branch: String,
        /// What reopens the chat that came with the snapshot, on the device it landed on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<String>,
        /// The receiver durably staged the chat for the named ownership transfer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<SnapshotId>,
    },
    Failed {
        reason: String,
    },
}

impl Outcome {
    pub(super) fn of(result: Result<Self>) -> Self {
        result.unwrap_or_else(|error| Self::Failed {
            reason: printable(&format!("{error:#}"), MAX_TEXT),
        })
    }

    /// A peer's outcome is printed to a terminal.
    pub fn valid(&self) -> bool {
        let text = |text: &str, max| text.len() <= max && !text.chars().any(char::is_control);
        match self {
            Self::Landed {
                path,
                branch,
                resume,
                ..
            } => {
                text(path, MAX_TEXT)
                    && text(branch, MAX_TEXT)
                    && resume
                        .as_deref()
                        .is_none_or(|resume| text(resume, 2 * MAX_TEXT))
            }
            Self::Failed { reason } => text(reason, MAX_TEXT),
        }
    }

    pub(super) fn line(&self) -> Result<Vec<u8>> {
        let mut line = serde_json::to_vec(self)?;
        line.push(b'\n');
        Ok(line)
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Request<'a> {
    Sync {
        version: u64,
        device: &'a DeviceId,
        key: &'a str,
        project: &'a ProjectKey,
        snapshot: &'a SnapshotId,
        /// Whether the caller holds the snapshot.
        send: bool,
    },
    Report {
        version: u64,
        device: &'a DeviceId,
        key: &'a str,
        snapshot: &'a SnapshotId,
        outcome: &'a Outcome,
    },
    /// A chat: the caller sends it for the checkout `path` of `project`, or fetches the one
    /// that was offered with `snapshot`.
    Chat {
        version: u64,
        device: &'a DeviceId,
        key: &'a str,
        snapshot: &'a SnapshotId,
        #[serde(skip_serializing_if = "Option::is_none")]
        project: Option<&'a ProjectKey>,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<&'a str>,
        send: bool,
    },
    /// The connection becomes one end of a terminal stream, whose other end waits on the peer.
    Terminal {
        version: u64,
        device: &'a DeviceId,
        key: &'a str,
        stream: &'a RequestId,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Reply {
    Ready,
    Landed {
        path: String,
        branch: String,
        #[serde(default)]
        resume: Option<String>,
        #[serde(default)]
        checkpoint: Option<SnapshotId>,
    },
    Failed {
        reason: String,
    },
    Staged {
        checkpoint: SnapshotId,
    },
    #[serde(other)]
    Refused,
}

impl Reply {
    fn outcome(self) -> Option<Outcome> {
        let outcome = match self {
            Self::Landed {
                path,
                branch,
                resume,
                checkpoint,
            } => Outcome::Landed {
                path,
                branch,
                resume,
                checkpoint,
            },
            Self::Failed { reason } => Outcome::Failed { reason },
            Self::Ready | Self::Staged { .. } | Self::Refused => return None,
        };
        outcome.valid().then_some(outcome)
    }
}

/// An authenticated peer's transfer request.
pub(super) struct Accepted<'a> {
    pub dirs: &'a Dirs,
    pub config: Config,
    pub peer: Peer,
    pub snapshot: SnapshotId,
    pub action: Action,
}

pub(super) enum Action {
    /// The caller holds the snapshot and this profile fetches it.
    Fetch(ProjectKey),
    /// This profile offered the snapshot and the caller fetches it.
    Upload(ProjectKey),
    /// The caller landed, or could not land, a snapshot that this profile offered.
    Report(Outcome),
    /// The caller sends a chat for this checkout of the project.
    Install(ProjectKey, String),
    /// This profile offered a chat with the snapshot and the caller fetches it.
    Chat,
}

fn reference(id: &SnapshotId) -> String {
    format!("refs/crit/sync/{id}")
}

fn commit(checkout: &Path, revision: &str) -> Result<String> {
    let output = checked(
        git(checkout).args(["rev-parse", "--verify", "--end-of-options", revision]),
        "resolve a commit",
    )?;
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

fn chat_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// A chat on the wire: one line that lists each file's name and size, then the files' bytes.
pub(super) fn write_chat(files: &[(String, Vec<u8>)], mut output: impl Write) -> Result<()> {
    let index: Vec<_> = files
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.len()))
        .collect();
    let mut line = serde_json::to_vec(&index)?;
    ensure!(
        files.len() <= MAX_CHAT_FILES && line.len() < MAX_CHAT_INDEX,
        "the chat has too many files"
    );
    line.push(b'\n');
    output.write_all(&line)?;
    for (_, bytes) in files {
        output.write_all(bytes)?;
    }
    output.flush()?;
    Ok(())
}

/// Reads a chat that a peer sent, which names its files and their sizes as it likes.
/// The caller's reader retains any bytes following the payload.
pub(super) fn read_chat(input: &mut impl BufRead) -> Result<ChatFiles> {
    let mut line = Vec::new();
    input
        .by_ref()
        .take((MAX_CHAT_INDEX + 1) as u64)
        .read_until(b'\n', &mut line)
        .context("the chat did not arrive")?;
    if line.last() != Some(&b'\n') {
        ensure!(line.len() <= MAX_CHAT_INDEX, "invalid chat");
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "failed to fill whole buffer",
        ))
        .context("the chat did not arrive");
    }
    let index: Vec<(String, u64)> = serde_json::from_slice(&line).ok().context("invalid chat")?;
    let total = index
        .iter()
        .try_fold(0u64, |total, (_, size)| total.checked_add(*size));
    ensure!(
        index.len() <= MAX_CHAT_FILES
            && index.iter().all(|(name, _)| chat_name(name))
            && total.is_some_and(|total| total <= MAX_CHAT),
        "invalid chat"
    );
    let mut files = Vec::with_capacity(index.len());
    for (name, size) in index {
        let mut bytes = vec![0; size as usize];
        input
            .read_exact(&mut bytes)
            .context("the chat did not arrive")?;
        files.push((name, bytes));
    }
    Ok(files)
}

/// Writes the current files to a Git tree without changing the checkout or its real index.
fn working_tree(checkout: &Path) -> Result<String> {
    let index = checked(
        git(checkout).args(["rev-parse", "--path-format=absolute", "--git-path", "index"]),
        "locate the Git index",
    )?;
    let index = Path::new(std::str::from_utf8(&index.stdout)?.trim_end());
    let scratch = tempfile::tempdir_in(index.parent().context("the Git index has no folder")?)?;
    let staged = scratch.path().join("index");
    // The copy keeps Git's record of unchanged files, so only changed ones are read again.
    match fs::copy(index, &staged) {
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("copying the Git index"),
    }
    checked(
        git(checkout)
            .env("GIT_INDEX_FILE", &staged)
            .args(["add", "--all"]),
        "record uncommitted changes",
    )?;
    let tree = checked(
        git(checkout)
            .env("GIT_INDEX_FILE", &staged)
            .arg("write-tree"),
        "record uncommitted changes",
    )?;
    Ok(std::str::from_utf8(&tree.stdout)?.trim_end().to_owned())
}

/// Records the checkout's commit and every uncommitted change that Git does not ignore as one
/// commit, leaving the checkout and its index as they are.
fn snapshot(checkout: &Path, id: &SnapshotId) -> Result<(String, Option<String>)> {
    let head = commit(checkout, "HEAD^{commit}").context("the checkout has no commits")?;
    let tree = working_tree(checkout)?;
    let mut message = String::from("Crit snapshot\n");
    let branch = git(checkout)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .context("could not read the current branch")?;
    let branch = if branch.status.success() {
        let branch = std::str::from_utf8(&branch.stdout)?.trim_end();
        message.push_str(&format!("\nbranch: {branch}\n"));
        Some(branch.to_owned())
    } else {
        None
    };
    if let Some(origin) = crate::hosting::origin(checkout) {
        message.push_str(&format!("origin: {origin}\n"));
    }
    let mut record = git(checkout);
    for role in ["AUTHOR", "COMMITTER"] {
        record
            .env(format!("GIT_{role}_NAME"), "Crit")
            .env(format!("GIT_{role}_EMAIL"), "crit@localhost");
    }
    let snapshot = checked(
        record.args(["commit-tree", &tree, "-p", &head, "-m", &message]),
        "record the snapshot",
    )?;
    checked(
        git(checkout).args([
            "update-ref",
            &reference(id),
            std::str::from_utf8(&snapshot.stdout)?.trim_end(),
        ]),
        "record the snapshot",
    )?;
    Ok((head, branch))
}

fn discard(checkout: &Path, id: &SnapshotId) {
    let _ = git(checkout)
        .args(["update-ref", "-d", &reference(id)])
        .output();
}

/// Git status hides ignored files, and read-tree will overwrite them. Test just
/// the incoming additions, including leading symlinks and file/directory conflicts.
pub(super) fn additions_fit(path: &Path, head: &str, incoming: &str) -> Result<bool> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let added = checked(
        git(path).args([
            "diff",
            "--no-renames",
            "--diff-filter=A",
            "--name-only",
            "-z",
            head,
            incoming,
            "--",
        ]),
        "inspect incoming files",
    )?;
    for name in added.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let mut entry = path.to_owned();
        let mut parts = Path::new(OsStr::from_bytes(name)).components().peekable();
        while let Some(part) = parts.next() {
            entry.push(part);
            match entry.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Ok(metadata) if metadata.is_dir() && parts.peek().is_some() => (),
                _ => return Ok(false),
            }
        }
    }
    Ok(true)
}

/// Opens the snapshot's branch at its commit in the project that `checkout` belongs to and
/// applies its uncommitted changes there. Work that the project already holds stays where it
/// is: a branch that is not simply behind the snapshot gets a new branch beside it.
fn land(checkout: &Path, id: &SnapshotId) -> Result<Outcome> {
    let repository = worktree::discover(checkout)?;
    let reference = reference(id);
    let snapshot = commit(checkout, &format!("{reference}^{{commit}}"))?;
    let parent = commit(checkout, &format!("{reference}^1"))?;
    let message = checked(
        git(checkout).args(["show", "--no-patch", "--format=%B", &snapshot]),
        "read the snapshot",
    )?;
    let short = &id.to_string()[..8];
    let message = String::from_utf8_lossy(&message.stdout);
    if let Some(sent) = message
        .lines()
        .find_map(|line| line.strip_prefix("origin: "))
        && let Some(local) = crate::hosting::origin(checkout)
    {
        ensure!(
            sent == local,
            "the linked checkout has a different remote repository"
        );
    }
    let name = message
        .lines()
        .find_map(|line| line.strip_prefix("branch: "))
        .filter(|name| name.len() <= 255 && !name.chars().any(char::is_control))
        .map_or_else(|| format!("crit-{short}"), str::to_owned);
    let beside = || worktree::create(&repository, &format!("{name}-{short}"), Some(&parent));
    let behind = |revision: &str| -> Result<bool> {
        let status = git(checkout)
            .args(["merge-base", "--is-ancestor", revision, &parent])
            .status()
            .context("could not compare commits")?;
        Ok(status.success())
    };
    let open = worktree::list(&repository)?
        .into_iter()
        .find(|tree| tree.branch == name && tree.is_checkout());
    let tree = if let Some(open) = open {
        let status = checked(
            git(&open.path).args(["status", "--porcelain", "--untracked-files=normal"]),
            "inspect the checkout",
        )?;
        if status.stdout.is_empty()
            && behind(&open.head)?
            && additions_fit(&open.path, &open.head, &snapshot)?
        {
            checked(
                git(&open.path).args([
                    "merge",
                    "--ff-only",
                    "--no-overwrite-ignore",
                    "--quiet",
                    &parent,
                ]),
                "fast-forward the checkout",
            )?;
            open
        } else {
            beside()?
        }
    } else if worktree::branch_exists(&repository, &name)? {
        let branch = format!("refs/heads/{name}");
        if behind(&branch)? {
            checked(
                git(checkout).args(["update-ref", &branch, &parent]),
                "fast-forward the branch",
            )?;
            worktree::create(&repository, &name, None)?
        } else {
            beside()?
        }
    } else {
        worktree::create(&repository, &name, Some(&parent))?
    };
    apply_snapshot(&tree.path, &snapshot, &parent)?;
    discard(checkout, id);
    Ok(Outcome::Landed {
        path: tree
            .path
            .into_os_string()
            .into_string()
            .ok()
            .context("the checkout's path is not UTF-8")?,
        branch: tree.branch,
        resume: None,
        checkpoint: None,
    })
}

fn apply_snapshot(checkout: &Path, snapshot: &str, parent: &str) -> Result<()> {
    if commit(checkout, &format!("{snapshot}^{{tree}}"))?
        != commit(checkout, &format!("{parent}^{{tree}}"))?
    {
        // The index then returns to the commit, which leaves the changes uncommitted.
        for args in [
            &["read-tree", "-m", "-u", parent, snapshot][..],
            &["reset", "--quiet"],
        ] {
            checked(git(checkout).args(args), "apply uncommitted changes")?;
        }
    }
    Ok(())
}

fn checkpoint_ref(id: &SnapshotId) -> String {
    format!("refs/crit/checkpoints/{id}")
}

pub(super) fn preserve(checkout: &Path, id: &SnapshotId, snapshot: &str) -> Result<()> {
    checked(
        git(checkout).args(["update-ref", &checkpoint_ref(id), snapshot]),
        "keep the acknowledged Git checkpoint",
    )?;
    Ok(())
}

pub(super) fn retire(checkout: &Path, id: &SnapshotId, snapshot: &str) -> Result<()> {
    let reference = checkpoint_ref(id);
    let status = git(checkout)
        .args(["show-ref", "--verify", "--quiet", &reference])
        .status()?;
    if status.code() == Some(1) {
        return Ok(());
    }
    ensure!(
        status.success(),
        "could not inspect the installed Git checkpoint"
    );
    checked(
        git(checkout).args(["update-ref", "-d", &reference, snapshot]),
        "retire the installed Git checkpoint",
    )?;
    Ok(())
}

/// Different snapshots can land in the same branch. Serialize their selection of an
/// existing clean checkout with applying its tree, so concurrent sends preserve each other.
fn project_lock(dirs: &Dirs, project: &ProjectKey) -> Result<File> {
    let lock = open_lock(&dirs.root.join("project-locks").join(project.to_string()))?;
    flock(&lock, libc::LOCK_EX)?;
    Ok(lock)
}

/// Another local pane may have edited or replaced the landed checkout while this grant
/// was offline. In that case open the sealed tree beside it and leave its edits alone.
pub(super) fn checkpoint_checkout(
    dirs: &Dirs,
    project: &ProjectKey,
    main: &Path,
    path: &Path,
    id: &SnapshotId,
    snapshot: &str,
) -> Result<std::path::PathBuf> {
    let _project = project_lock(dirs, project)?;
    let repository = worktree::discover(main)?;
    ensure!(
        commit(main, &checkpoint_ref(id))? == snapshot,
        "the acknowledged Git checkpoint is missing"
    );
    let parent = commit(main, &format!("{snapshot}^1"))?;
    let expected = commit(main, &format!("{snapshot}^{{tree}}"))?;
    let trees = worktree::list(&repository)?;
    let name = format!("crit-resume-{id}");
    for tree in trees
        .iter()
        .filter(|tree| tree.is_checkout() && (tree.path == path || tree.branch == name))
    {
        if tree.head == parent && working_tree(&tree.path)? == expected {
            return Ok(tree.path.clone());
        }
    }
    let branch = if worktree::branch_exists(&repository, &name)? {
        format!("{name}-{}", SnapshotId::random()?)
    } else {
        name
    };
    let tree = worktree::create(&repository, &branch, Some(&parent))?;
    apply_snapshot(&tree.path, snapshot, &parent)?;
    Ok(tree.path)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Landing {
    project: ProjectKey,
    commit: String,
    outcome: Outcome,
}

fn cached_landing(path: &Path, project: &ProjectKey) -> Result<Option<Outcome>> {
    let cached: Option<Landing> = read_json(path)?;
    cached
        .map(|cached| {
            ensure!(
                cached.project == *project,
                "that snapshot landed for a different project"
            );
            Ok(cached.outcome)
        })
        .transpose()
}

fn save_landing(path: &Path, project: &ProjectKey, commit: &str, outcome: &Outcome) -> Result<()> {
    write_json(
        path,
        &Landing {
            project: project.clone(),
            commit: commit.to_owned(),
            outcome: outcome.clone(),
        },
        true,
    )
}

pub(super) fn verify_landing(
    dirs: &Dirs,
    peer: &Peer,
    snapshot: &SnapshotId,
    project: &ProjectKey,
    path: &Path,
) -> Result<String> {
    let cached: Landing = read_json(&ownership::landing_path(dirs, peer, snapshot))?
        .context("the snapshot did not land here")?;
    ensure!(
        cached.project == *project
            && matches!(cached.outcome, Outcome::Landed {path: landed, ..} if Path::new(&landed) == path),
        "the snapshot did not land in that checkout"
    );
    Ok(cached.commit)
}

/// Persist the intent before touching the checkout. After a crash inside Git, a replay must
/// leave any intervening user changes alone; the source still holds its authoritative copy.
fn land_once(
    dirs: &Dirs,
    checkout: &Path,
    id: &SnapshotId,
    project: &ProjectKey,
    receipt: &Path,
) -> Result<Outcome> {
    let interrupted = Outcome::Failed {
        reason: "the transfer was interrupted while landing the checkout; send a fresh checkpoint"
            .to_owned(),
    };
    let snapshot = commit(checkout, &format!("{}^{{commit}}", reference(id)))?;
    save_landing(receipt, project, &snapshot, &interrupted)?;
    let _project = project_lock(dirs, project)?;
    let result = Outcome::of(land(checkout, id));
    if matches!(result, Outcome::Failed { .. }) {
        discard(checkout, id);
    }
    save_landing(receipt, project, &snapshot, &result)?;
    Ok(result)
}

fn upload(checkout: &Path, id: &SnapshotId, input: Stdio, output: Stdio) -> Result<()> {
    let status = git(checkout)
        .args(["-c", "uploadpack.hideRefs=refs"])
        .args(["-c", "uploadpack.hideRefs=HEAD", "-c"])
        .arg(format!("uploadpack.hideRefs=!{}", reference(id)))
        .args(["upload-pack", "."])
        .stdin(input)
        .stdout(output)
        .stderr(Stdio::null())
        .status()
        .context("could not run git upload-pack")?;
    ensure!(status.success(), "sending the snapshot failed");
    Ok(())
}

fn fetch(
    checkout: &Path,
    id: &SnapshotId,
    input: &impl AsRawFd,
    output: &impl AsRawFd,
) -> Result<()> {
    // Unlike the descriptors Rust opens, these copies stay open in the Git processes.
    let inherited = |fd: &dyn AsRawFd| -> io::Result<OwnedFd> {
        match unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD, 10) } {
            -1 => Err(io::Error::last_os_error()),
            copy => Ok(unsafe { OwnedFd::from_raw_fd(copy) }),
        }
    };
    let (input, output) = (inherited(input)?, inherited(output)?);
    let reference = reference(id);
    checked(
        git(checkout)
            .args(["-c", "protocol.fd.allow=always", "fetch", "--quiet"])
            .args([
                "--no-tags",
                "--no-recurse-submodules",
                "--no-write-fetch-head",
            ])
            .arg(format!("fd::{},{}", input.as_raw_fd(), output.as_raw_fd()))
            .arg(format!("+{reference}:{reference}")),
        "receive the snapshot",
    )?;
    Ok(())
}

pub(super) fn duplicate(fd: &impl AsRawFd) -> io::Result<OwnedFd> {
    unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) }.try_clone_to_owned()
}

fn current_pairing(dirs: &Dirs, expected: &Config, peer: &Peer) -> Result<Config> {
    let current = dirs.config()?.context("link is not initialized")?;
    ensure!(
        current.device == expected.device && current.peers.contains(peer),
        "the pairing changed"
    );
    ownership::check_work_capability(dirs, &current, peer)?;
    Ok(current)
}

fn can_share_checkout(
    config: &Config,
    peer: &Peer,
    project: &ProjectKey,
    path: Option<&str>,
) -> bool {
    config.can_share_project(peer, project)
        && path
            .is_none_or(|path| peer.allows_job(config.work, config.work_checkout(Path::new(path))))
}

fn authorize_project(
    config: &Config,
    peer: &Peer,
    project: &ProjectKey,
    path: Option<&str>,
) -> Result<()> {
    ensure!(
        can_share_checkout(config, peer, project, path),
        "this project cannot be shared with that device"
    );
    Ok(())
}

fn linked_checkout<'a>(config: &'a Config, project: &ProjectKey) -> Result<&'a str> {
    let linked = config
        .projects
        .iter()
        .find(|linked| linked.key == *project)
        .context(NOT_LINKED)?;
    ensure!(
        projects::identify(Path::new(&linked.path))? == *linked,
        "the checkout at the linked path has changed"
    );
    Ok(&linked.path)
}

/// A download or report must still match the offer and its current authorization.
fn transfer_checkout(
    dirs: &Dirs,
    config: &Config,
    peer: &Peer,
    snapshot: &SnapshotId,
    action: &Action,
) -> Result<String> {
    ensure!(peer.can_control(config.work), "this pairing is status-only");
    let offered = |project: Option<&ProjectKey>| {
        dirs.offer(&peer.device, snapshot)?
            .filter(|offer| {
                project.is_none_or(|key| offer.project == *key)
                    && can_share_checkout(config, peer, &offer.project, Some(&offer.checkout))
                    && peer.allows_job(config.work, offer.work)
            })
            .context("that snapshot is not on offer")
    };
    let linked = |project: &ProjectKey| {
        authorize_project(config, peer, project, None)?;
        linked_checkout(config, project)
    };
    Ok(match action {
        Action::Fetch(project) => linked(project)?.to_owned(),
        Action::Upload(project) => offered(Some(project))?.checkout,
        Action::Install(project, path) => {
            let repository = worktree::discover(Path::new(linked(project)?))?;
            ensure!(
                worktree::list(&repository)?
                    .iter()
                    .any(|tree| tree.is_checkout() && tree.path == Path::new(path)),
                "that folder is not a checkout of the project"
            );
            path.clone()
        }
        Action::Chat => {
            let offer = offered(None)?;
            ensure!(offer.chat, "no chat is on offer");
            offer.checkout
        }
        Action::Report(outcome) => {
            ensure!(outcome.valid(), "invalid outcome");
            offered(None)?.checkout
        }
    })
}

/// Serves one transfer request and returns when its Git process has finished.
pub(super) fn accept<R: Read + AsRawFd, W: Write + AsRawFd>(
    request: Accepted<'_>,
    mut stream: Stream<R, W>,
    timing: Timing,
) -> Result<()> {
    let Accepted {
        dirs,
        config,
        peer,
        snapshot,
        action,
    } = request;
    let prepared = current_pairing(dirs, &config, &peer)
        .and_then(|current| transfer_checkout(dirs, &current, &peer, &snapshot, &action));
    let deadline = Instant::now() + timing.handshake;
    let checkout = match prepared {
        Ok(checkout) => checkout,
        Err(error) => {
            stream.send(&Outcome::of(Err(error)).line()?, deadline, None)?;
            return Ok(());
        }
    };
    let checkout = Path::new(&checkout);
    let landing = if let Action::Fetch(project) = &action {
        let (path, lock) = ownership::landing_lock(dirs, &peer, &snapshot)?;
        if let Some(landed) = cached_landing(&path, project)? {
            stream.send(&landed.line()?, deadline, None)?;
            return Ok(());
        }
        Some((path, lock))
    } else {
        None
    };
    if let Action::Report(outcome) = &action {
        // The caller hangs up as soon as it reads the answer.
        dirs.write_result(&snapshot, outcome)?;
    }
    stream.send(READY, deadline, None)?;
    if let Action::Report(_) = action {
        return Ok(());
    }
    let (input, mut output) = stream
        .into_inner()
        .context("the peer sent data before the transfer")?;
    match action {
        Action::Fetch(project) => {
            let outcome = Outcome::of(fetch(checkout, &snapshot, &input, &output).and_then(|()| {
                let (receipt, _lock) = landing.as_ref().unwrap();
                land_once(dirs, checkout, &snapshot, &project, receipt)
            }));
            output.write_all(&outcome.line()?)?;
            Ok(())
        }
        Action::Install(project, _) => {
            let mut input = BufReader::new(input);
            let staged = read_chat(&mut input).and_then(|files| {
                ownership::stage(dirs, &peer, &snapshot, &project, checkout, files)
            });
            let line = match staged {
                Ok(()) => {
                    let mut line = serde_json::to_vec(
                        &serde_json::json!({"type":"staged", "checkpoint":snapshot}),
                    )?;
                    line.push(b'\n');
                    line
                }
                Err(error) => Outcome::of(Err(error)).line()?,
            };
            output.write_all(&line)?;
            Ok(())
        }
        Action::Chat => {
            let mut chat = File::open(dirs.offer_chat_path(&peer.device, &snapshot))?;
            io::copy(&mut chat, &mut output)?;
            Ok(())
        }
        _ => upload(
            checkout,
            &snapshot,
            duplicate(&input)?.into(),
            duplicate(&output)?.into(),
        ),
    }
}

/// A connection that this device opened, and the transport that carries it.
pub(super) struct Dialed {
    _child: DialChild,
    pub input: File,
    pub output: File,
}

impl Dialed {
    pub fn into_parts(self) -> (File, File, DialChild) {
        (self.input, self.output, self._child)
    }
}

/// Opens this device's connection for a terminal stream. `timing.handshake` is how long the
/// peer has to find its end.
pub(super) fn dial_terminal(
    config: &Config,
    peer: &Peer,
    stream: &RequestId,
    timing: Timing,
    refused: &mut impl FnMut() -> Option<String>,
) -> Result<Dialed> {
    let request = Request::Terminal {
        version: VERSION,
        device: &config.device,
        key: &peer.key,
        stream,
    };
    match dial_with(peer, &request, timing, |input, deadline| {
        read_reply_until(input, deadline, Some(refused))
    })? {
        (dialed, Reply::Ready) => Ok(dialed),
        (_, Reply::Failed { reason }) => bail!("{}", printable(&reason, MAX_TEXT)),
        _ => bail!("link refused; the peer may run an older Crit"),
    }
}

fn dial(peer: &Peer, request: &Request<'_>, timing: Timing) -> Result<(Dialed, Reply)> {
    dial_with(peer, request, timing, read_reply)
}

fn dial_with(
    peer: &Peer,
    request: &Request<'_>,
    timing: Timing,
    reply: impl FnOnce(&File, Instant) -> Result<Reply>,
) -> Result<(Dialed, Reply)> {
    let command = peer.command.as_deref().context("link refused")?;
    let (child, input, output) = DialChild::spawn(command)?;
    let mut dialed = Dialed {
        _child: child,
        input: OwnedFd::from(input).into(),
        output: OwnedFd::from(output).into(),
    };
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    dialed.output.write_all(&line).context("link refused")?;
    let reply = reply(&dialed.input, Instant::now() + timing.handshake)?;
    Ok((dialed, reply))
}

/// Reads one line and nothing after it: what follows belongs to the transfer.
fn read_reply(input: &File, deadline: Instant) -> Result<Reply> {
    read_reply_until(input, deadline, None)
}

fn read_reply_until(
    mut input: &File,
    deadline: Instant,
    mut refused: Option<&mut dyn FnMut() -> Option<String>>,
) -> Result<Reply> {
    let mut line = Vec::new();
    let mut fds = [libc::pollfd {
        fd: input.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    loop {
        let now = Instant::now();
        ensure!(now < deadline, "the peer did not answer");
        let check = if refused.is_some() {
            (now + Duration::from_millis(200)).min(deadline)
        } else {
            deadline
        };
        if !ready(&mut fds, check)? {
            if let Some(reason) = refused.as_mut().and_then(|refused| refused()) {
                bail!("{reason}");
            }
            continue;
        }
        let mut byte = [0];
        ensure!(input.read(&mut byte)? == 1, "link refused");
        if byte[0] == b'\n' {
            return serde_json::from_slice(&line).ok().context("link refused");
        }
        ensure!(line.len() < MAX_LINE, "link refused");
        line.push(byte[0]);
    }
}

fn push(
    config: &Config,
    peer: &Peer,
    checkout: &Path,
    project: &ProjectKey,
    id: &SnapshotId,
    timing: Timing,
) -> Result<Outcome> {
    let request = Request::Sync {
        version: VERSION,
        device: &config.device,
        key: &peer.key,
        project,
        snapshot: id,
        send: true,
    };
    let (dialed, reply) = dial(peer, &request, timing)?;
    let Reply::Ready = reply else {
        return reply
            .outcome()
            .context("link refused; the peer may run an older Crit");
    };
    let reader = dialed.input.try_clone()?;
    // The peer's fetch ends when no writer of this connection remains.
    upload(checkout, id, dialed.input.into(), dialed.output.into())?;
    read_reply(&reader, Instant::now() + LANDING)?
        .outcome()
        .context("the peer did not confirm the transfer")
}

/// Stages the checkpoint at the peer and verifies its acknowledgment.
fn send_chat(
    config: &Config,
    peer: &Peer,
    project: &ProjectKey,
    id: &SnapshotId,
    path: &str,
    files: &[(String, Vec<u8>)],
    timing: Timing,
) -> Result<()> {
    let request = Request::Chat {
        version: VERSION,
        device: &config.device,
        key: &peer.key,
        snapshot: id,
        project: Some(project),
        path: Some(path),
        send: true,
    };
    let (dialed, reply) = dial(peer, &request, timing)?;
    match reply {
        Reply::Ready => (),
        Reply::Failed { reason } => bail!("{}", printable(&reason, MAX_TEXT)),
        _ => bail!("link refused; the peer may run an older Crit"),
    }
    write_chat(files, &dialed.output)?;
    match read_reply(&dialed.input, Instant::now() + LANDING)? {
        Reply::Staged { checkpoint } if checkpoint == *id => Ok(()),
        Reply::Failed { reason } => bail!("{}", printable(&reason, MAX_TEXT)),
        _ => bail!("the peer did not confirm the chat"),
    }
}

/// Fetches and durably stages the chat offered with this snapshot.
fn fetch_chat(
    dirs: &Dirs,
    config: &Config,
    peer: &Peer,
    id: &SnapshotId,
    project: &ProjectKey,
    path: &str,
    timing: Timing,
) -> Result<()> {
    let request = Request::Chat {
        version: VERSION,
        device: &config.device,
        key: &peer.key,
        snapshot: id,
        project: None,
        path: None,
        send: false,
    };
    let (dialed, reply) = dial(peer, &request, timing)?;
    let Reply::Ready = reply else {
        bail!("the chat was withdrawn");
    };
    let mut input = BufReader::new(&dialed.input);
    let files = read_chat(&mut input)?;
    drop(dialed);
    ownership::stage(dirs, peer, id, project, Path::new(path), files)
}

/// Why a chat is missing from a checkout that landed at `path`.
fn without_chat(path: &str) -> String {
    format!("the checkout landed at {path}, but its chat could not be opened there")
}

fn offer(
    dirs: &Dirs,
    peer: &Peer,
    project: &Project,
    id: &SnapshotId,
    chat: Option<&[(String, Vec<u8>)]>,
    work: bool,
) -> Result<Outcome> {
    // The chat is in place before the peer hears of the offer.
    let offered = chat
        .map_or(Ok(()), |files| {
            dirs.write_offer_chat(&peer.device, id, |file| write_chat(files, file))
        })
        .and_then(|()| {
            dirs.write_offer(
                &peer.device,
                id,
                &Offer {
                    project: project.key.clone(),
                    checkout: project.path.clone(),
                    chat: chat.is_some(),
                    work,
                },
            )
        });
    if let Err(error) = offered {
        dirs.remove_offer(&peer.device, id);
        return Err(error);
    }
    let deadline = Instant::now() + ANSWER;
    let outcome = loop {
        match dirs.take_result(id) {
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Ok(None) => break Err(anyhow::anyhow!("no answer; open Crit there and try again")),
            Ok(Some(outcome)) => break Ok(outcome),
            Err(error) => break Err(error),
        }
    };
    dirs.remove_offer(&peer.device, id);
    outcome
}

/// What became of a checkout of the project named `project` that was sent to a peer.
pub(super) struct Sent {
    pub project: String,
    pub outcome: Outcome,
}

/// Sends the checkout at `path` to the linked checkout of the same project on the peer that
/// `chosen` picks. `chat` names an agent and what reopens its chat here: that chat goes along
/// and is installed for the checkout that the snapshot lands in.
pub(super) fn send(
    dirs: &Dirs,
    chosen: impl Fn(&Peer) -> bool,
    path: &Path,
    chat: Option<(&str, &str)>,
    job: Option<ownership::Moving<'_>>,
    timing: Timing,
) -> Result<Sent> {
    let config = dirs.config()?.context("run crit link init first")?;
    let peer = config
        .peers
        .iter()
        .find(|peer| chosen(peer))
        .context("no peer with that label")?;
    ownership::check_work_capability(dirs, &config, peer)?;
    let checkout = worktree::discover(path)?.root;
    let project = projects::identify(&checkout)?;
    authorize_project(&config, peer, &project.key, Some(&project.path))?;
    let name = projects::name(&project.path).to_owned();
    let id = SnapshotId::random()?;
    let grant = match (job, chat) {
        (Some(moving), Some((kind, _))) => Some(ownership::prepare(
            dirs,
            &config,
            peer,
            moving,
            &project.key,
            &id,
            kind,
        )?),
        (None, None) => None,
        _ => bail!("a chat transfer requires the stable job ID"),
    };
    let files = match chat {
        Some((kind, resume)) => {
            // The chat is installed for the top folder of the checkout it lands in.
            ensure!(
                fs::canonicalize(path)? == fs::canonicalize(&checkout)?,
                "the agent runs in a subfolder of its checkout, where its chat cannot follow"
            );
            let mut files = crate::chat_transfer::pack(kind, resume, path)?;
            ownership::seal(&mut files, grant.as_ref().unwrap())?;
            Some(files)
        }
        None => None,
    };
    let work =
        config.project_is_work(&project.key) || grant.as_ref().is_some_and(|grant| grant.work);
    let authorized = || -> Result<()> {
        let current = current_pairing(dirs, &config, peer)?;
        authorize_project(&current, peer, &project.key, Some(&project.path))?;
        ensure!(
            peer.allows_job(current.work, work),
            "this device cannot receive work chats"
        );
        Ok(())
    };
    let (head, branch) = snapshot(&checkout, &id)?;
    let outcome = authorized().and_then(|()| {
        if peer.command.is_none() {
            return offer(dirs, peer, &project, &id, files.as_deref(), work);
        }
        push(&config, peer, &checkout, &project.key, &id, timing).and_then(|outcome| {
            match (outcome, &files) {
                (Outcome::Landed { path, branch, .. }, Some(files)) => {
                    authorized()?;
                    send_chat(&config, peer, &project.key, &id, &path, files, timing)
                        .with_context(|| without_chat(&path))?;
                    Ok(Outcome::Landed {
                        path,
                        branch,
                        resume: None,
                        checkpoint: Some(id.clone()),
                    })
                }
                (outcome, _) => Ok(outcome),
            }
        })
    });
    discard(&checkout, &id);
    let outcome = outcome.with_context(|| format!("sending to {}", peer.label))?;
    if let Some(grant) = &grant
        && let Outcome::Landed { checkpoint, .. } = &outcome
    {
        ensure!(
            checkpoint.as_ref() == Some(&id),
            "the peer did not acknowledge the chat checkpoint"
        );
        ownership::acknowledged(dirs, peer, grant, &project.key)?;
    }
    if matches!(outcome, Outcome::Landed { .. })
        && let Some(branch) = branch
    {
        let _ = crate::hosting::after_handoff(&checkout, &head, &branch, work);
    }
    Ok(Sent {
        project: name,
        outcome,
    })
}

/// Fetches a snapshot that `device` offered, lands it, and tells that peer how it went. With
/// `chat`, the offer holds an agent's chat, which is installed for the landed checkout.
pub(super) fn pull(
    dirs: &Dirs,
    device: &DeviceId,
    project: &ProjectKey,
    id: &SnapshotId,
    chat: bool,
    timing: Timing,
) -> Result<()> {
    let config = dirs.config()?.context("link is not initialized")?;
    let peer = config
        .peers
        .iter()
        .find(|peer| peer.device == *device)
        .context("unknown link peer")?;
    ownership::check_work_capability(dirs, &config, peer)?;
    authorize_project(&config, peer, project, None)?;
    let outcome = Outcome::of((|| {
        let checkout = Path::new(linked_checkout(&config, project)?);
        let (receipt, _lock) = ownership::landing_lock(dirs, peer, id)?;
        let landed = match cached_landing(&receipt, project)? {
            Some(landed) => landed,
            None => {
                let request = Request::Sync {
                    version: VERSION,
                    device: &config.device,
                    key: &peer.key,
                    project,
                    snapshot: id,
                    send: false,
                };
                let (dialed, reply) = dial(peer, &request, timing)?;
                let Reply::Ready = reply else {
                    bail!("the offer was withdrawn")
                };
                fetch(checkout, id, &dialed.input, &dialed.output)?;
                drop(dialed);
                land_once(dirs, checkout, id, project, &receipt)?
            }
        };
        match landed {
            Outcome::Landed {
                path,
                branch,
                checkpoint: None,
                ..
            } if chat => {
                authorize_project(&current_pairing(dirs, &config, peer)?, peer, project, None)?;
                fetch_chat(dirs, &config, peer, id, project, &path, timing)
                    .with_context(|| without_chat(&path))?;
                let snapshot = verify_landing(dirs, peer, id, project, Path::new(&path))?;
                let staged = Outcome::Landed {
                    path,
                    branch,
                    resume: None,
                    checkpoint: Some(id.clone()),
                };
                save_landing(&receipt, project, &snapshot, &staged)?;
                Ok(staged)
            }
            landed => Ok(landed),
        }
    })());
    authorize_project(&current_pairing(dirs, &config, peer)?, peer, project, None)?;
    let report = Request::Report {
        version: VERSION,
        device: &config.device,
        key: &peer.key,
        snapshot: id,
        outcome: &outcome,
    };
    dial(peer, &report, timing)?;
    Ok(())
}

/// Starts `crit link pull` for a peer's offer. A window's own threads start panes, which
/// would inherit the connection that Git reads until its last writer closes it.
pub(super) fn spawn_pull(
    device: &DeviceId,
    project: &ProjectKey,
    id: &SnapshotId,
    chat: bool,
    running: &Arc<AtomicUsize>,
) {
    if running.fetch_add(1, Ordering::AcqRel) >= MAX_PULLS {
        running.fetch_sub(1, Ordering::AcqRel);
        return;
    }
    let child = crate::platform::running_executable().and_then(|crit| {
        Ok(Command::new(crit)
            .args([crate::CURRENT_BUILD_ARG, "link", "pull"])
            .args([device.to_string(), project.to_string(), id.to_string()])
            .args(chat.then_some("chat"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?)
    });
    let running = Arc::clone(running);
    let reap = child.ok().and_then(|mut child| {
        let running = Arc::clone(&running);
        thread::Builder::new()
            .name("crit-link-pull".to_owned())
            .spawn(move || {
                let _ = child.wait();
                running.fetch_sub(1, Ordering::AcqRel);
            })
            .ok()
    });
    if reap.is_none() {
        running.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(checkout: &Path, args: &[&str]) -> String {
        let output = checked(
            git(checkout)
                .args(["-c", "user.name=Crit Test"])
                .args(["-c", "user.email=crit@example.invalid"])
                .args(args),
            "change test repository",
        )
        .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    /// Snapshots the sender and lands it in the receiver: `(path, branch, snapshot ID)`.
    fn transfer(sender: &Path, receiver: &Path) -> (std::path::PathBuf, String, String) {
        let id = SnapshotId::random().unwrap();
        snapshot(sender, &id).unwrap();
        let reference = reference(&id);
        run(
            receiver,
            &[
                "fetch",
                "-q",
                sender.to_str().unwrap(),
                &format!("{reference}:{reference}"),
            ],
        );
        discard(sender, &id);
        let Outcome::Landed { path, branch, .. } = land(receiver, &id).unwrap() else {
            panic!("landing failed");
        };
        assert_eq!(run(receiver, &["for-each-ref", "refs/crit"]), "");
        (path.into(), branch, id.to_string())
    }

    #[test]
    fn a_chat_crosses_as_named_sized_files_and_an_untrusted_index_is_refused() {
        use serde_json::json;
        let files = vec![
            ("b.jsonl".to_owned(), vec![0, 159, 10, 13, 255]),
            ("a-1_meta.json".to_owned(), b"{}".to_vec()),
            ("empty".to_owned(), Vec::new()),
        ];
        let mut wire = Vec::new();
        write_chat(&files, &mut wire).unwrap();
        let next = b"{\"type\":\"next\"}\n";
        wire.extend_from_slice(next);
        for split in 0..=wire.len() {
            let (first, second) = wire.split_at(split);
            let mut input = BufReader::new(first.chain(second));
            assert_eq!(read_chat(&mut input).unwrap(), files);
            let mut following = Vec::new();
            input.read_until(b'\n', &mut following).unwrap();
            assert_eq!(following, next);
        }

        let many: Vec<_> = (0..=MAX_CHAT_FILES)
            .map(|i| json!([format!("f{i}"), 0]))
            .collect();
        for index in [
            json!([["../escape", 0]]),
            json!([[".hidden", 0]]),
            json!([["a/b", 0]]),
            json!([["", 0]]),
            json!([["n".repeat(129), 0]]),
            json!([["huge", MAX_CHAT + 1]]),
            json!([["a", u64::MAX], ["b", 2]]),
            json!(many),
            json!({"not": "a list"}),
        ] {
            let wire = format!("{index}\n");
            assert!(read_chat(&mut wire.as_bytes()).is_err(), "{index}");
        }

        wire.truncate(wire.len() - next.len() - 3);
        let error = read_chat(&mut wire.as_slice()).unwrap_err();
        assert_eq!(error.to_string(), "the chat did not arrive");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn a_chat_index_is_bounded_at_its_newline_and_read_in_chunks() {
        struct Counted<'a> {
            reader: BufReader<&'a [u8]>,
            calls: usize,
        }

        impl Read for Counted<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.calls += 1;
                self.reader.read(buf)
            }
        }

        impl BufRead for Counted<'_> {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                self.calls += 1;
                if self.calls == 2 {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.reader.fill_buf()
            }

            fn consume(&mut self, n: usize) {
                self.reader.consume(n);
            }
        }

        let mut wire = b"[]".to_vec();
        wire.resize(MAX_CHAT_INDEX, b' ');
        for mut truncated in [b"[]".as_slice(), wire.as_slice()] {
            let error = read_chat(&mut truncated).unwrap_err();
            assert_eq!(
                format!("{error:#}"),
                "the chat did not arrive: failed to fill whole buffer"
            );
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }

        wire.extend_from_slice(b"\nnext\n");
        let capacity = 8192;
        let mut input = Counted {
            reader: BufReader::with_capacity(capacity, wire.as_slice()),
            calls: 0,
        };
        assert!(read_chat(&mut input).unwrap().is_empty());
        assert!(input.calls <= (MAX_CHAT_INDEX + 1).div_ceil(capacity) + 1);
        assert_eq!(input.fill_buf().unwrap(), b"next\n");

        wire[MAX_CHAT_INDEX] = b' ';
        let mut input = wire.as_slice();
        assert_eq!(
            read_chat(&mut input).unwrap_err().to_string(),
            "invalid chat"
        );
        assert_eq!(input, b"next\n");
    }

    #[test]
    fn landing_preserves_ignored_and_hidden_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let sender = dir.path().join("source");
        let receiver = dir.path().join("peer");
        fs::create_dir(&sender).unwrap();
        run(&sender, &["init", "-q", "-b", "main"]);
        run(&sender, &["commit", "--allow-empty", "-qm", "first"]);
        run(dir.path(), &["clone", "-q", "source", "peer"]);
        fs::write(receiver.join(".git/info/exclude"), "config.local\n").unwrap();
        fs::write(receiver.join("config.local"), "private").unwrap();
        fs::write(sender.join("config.local"), "incoming").unwrap();
        let (path, _, _) = transfer(&sender, &receiver);
        assert_ne!(path, receiver);
        assert_eq!(
            fs::read_to_string(receiver.join("config.local")).unwrap(),
            "private"
        );
        assert_eq!(
            fs::read_to_string(path.join("config.local")).unwrap(),
            "incoming"
        );
        fs::remove_file(sender.join("config.local")).unwrap();
        run(&receiver, &["config", "status.showUntrackedFiles", "no"]);
        fs::write(receiver.join("untracked"), "local").unwrap();
        fs::write(sender.join("untracked"), "new").unwrap();
        let (path, _, _) = transfer(&sender, &receiver);
        assert_ne!(path, receiver);
        assert_eq!(
            fs::read_to_string(receiver.join("untracked")).unwrap(),
            "local"
        );
        assert_eq!(fs::read_to_string(path.join("untracked")).unwrap(), "new");
    }

    #[test]
    fn landing_fast_forwards_a_clean_checkout_and_leaves_other_work_alone() {
        let directory = tempfile::tempdir().unwrap();
        let sender = directory.path().join("sender");
        fs::create_dir(&sender).unwrap();
        run(&sender, &["init", "-q", "-b", "main"]);
        fs::write(sender.join("file.txt"), "one\n").unwrap();
        run(&sender, &["add", "--all"]);
        run(&sender, &["commit", "-q", "-m", "one"]);
        run(directory.path(), &["clone", "-q", "sender", "receiver"]);
        let receiver = fs::canonicalize(directory.path().join("receiver")).unwrap();

        fs::write(sender.join("file.txt"), "two\n").unwrap();
        run(&sender, &["commit", "-q", "--all", "-m", "two"]);
        fs::write(sender.join("file.txt"), "uncommitted\n").unwrap();
        fs::remove_file(sender.join("file.txt")).unwrap();
        fs::write(sender.join("new.txt"), "new\n").unwrap();
        let changes = " D file.txt\n?? new.txt\n";

        // The receiver's main checkout has the branch open, clean and one commit behind.
        let (path, branch, _) = transfer(&sender, &receiver);
        assert_eq!(
            (path.as_path(), branch.as_str()),
            (receiver.as_path(), "main")
        );
        assert_eq!(run(&receiver, &["log", "-1", "--format=%s"]), "two\n");
        assert_eq!(run(&receiver, &["status", "--porcelain"]), changes);
        assert_eq!(run(&sender, &["status", "--porcelain"]), changes);

        // That checkout now has uncommitted changes of its own.
        let (beside, branch, id) = transfer(&sender, &receiver);
        assert_eq!(branch, format!("main-{}", &id[..8]));
        assert_ne!(beside, receiver);
        assert_eq!(run(&beside, &["status", "--porcelain"]), changes);
        assert_eq!(run(&receiver, &["status", "--porcelain"]), changes);

        // A branch that the receiver committed to is not moved.
        run(&receiver, &["branch", "topic", "HEAD~1"]);
        let own = run(
            &receiver,
            &["commit-tree", "HEAD^{tree}", "-p", "topic", "-m", "own"],
        );
        run(
            &receiver,
            &["update-ref", "refs/heads/topic", own.trim_end()],
        );
        run(&sender, &["switch", "-q", "-c", "topic"]);
        let (_, branch, id) = transfer(&sender, &receiver);
        assert_eq!(branch, format!("topic-{}", &id[..8]));
        assert_eq!(run(&receiver, &["rev-parse", "topic"]), own);

        run(&sender, &["switch", "-q", "--detach"]);
        let (detached, branch, id) = transfer(&sender, &receiver);
        assert_eq!(branch, format!("crit-{}", &id[..8]));
        assert_eq!(run(&detached, &["status", "--porcelain"]), changes);
    }
}
