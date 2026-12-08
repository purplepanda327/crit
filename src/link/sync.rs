//! Copies a checkout's commits and uncommitted changes into a peer's linked checkout.
//!
//! The end that holds the snapshot runs `git upload-pack`, which shows that snapshot and
//! nothing else of the repository; the other end fetches it. Only the peer that paired with a
//! command can open a connection, so the other peer offers its snapshot over the status
//! session and the first one pulls it.

use super::{
    DeviceId, RequestId, SnapshotId, printable,
    projects::{self, Project, ProjectKey},
    protocol::{Timing, VERSION},
    store::{Config, Dirs, Offer, Peer},
    transport::{DialChild, MAX_LINE, Stream, ready},
};
use crate::worktree::{self, checked, git};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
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
    },
    Failed {
        reason: String,
    },
    /// The chat that the caller sent is in place.
    Installed {
        resume: String,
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
            } => Outcome::Landed {
                path,
                branch,
                resume,
            },
            Self::Failed { reason } => Outcome::Failed { reason },
            Self::Ready | Self::Installed { .. } | Self::Refused => return None,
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

/// Whether a peer's word for what reopens a chat can be passed on.
fn resume_valid(resume: &str) -> bool {
    !resume.is_empty() && resume.len() <= 2 * MAX_TEXT && !resume.chars().any(char::is_control)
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
fn read_chat(mut input: impl Read) -> Result<ChatFiles> {
    let mut line = Vec::new();
    loop {
        let mut byte = [0];
        input
            .read_exact(&mut byte)
            .context("the chat did not arrive")?;
        if byte[0] == b'\n' {
            break;
        }
        ensure!(line.len() < MAX_CHAT_INDEX, "invalid chat");
        line.push(byte[0]);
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

/// Records the checkout's commit and every uncommitted change that Git does not ignore as one
/// commit, leaving the checkout and its index as they are.
fn snapshot(checkout: &Path, id: &SnapshotId) -> Result<()> {
    let head = commit(checkout, "HEAD^{commit}").context("the checkout has no commits")?;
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
    let mut message = String::from("Crit snapshot\n");
    let branch = git(checkout)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .context("could not read the current branch")?;
    if branch.status.success() {
        message.push_str("\nbranch: ");
        message.push_str(std::str::from_utf8(&branch.stdout)?);
    }
    let mut record = git(checkout);
    for role in ["AUTHOR", "COMMITTER"] {
        record
            .env(format!("GIT_{role}_NAME"), "Crit")
            .env(format!("GIT_{role}_EMAIL"), "crit@localhost");
    }
    let snapshot = checked(
        record.args([
            "commit-tree",
            std::str::from_utf8(&tree.stdout)?.trim_end(),
            "-p",
            &head,
            "-m",
            &message,
        ]),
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
    Ok(())
}

fn discard(checkout: &Path, id: &SnapshotId) {
    let _ = git(checkout)
        .args(["update-ref", "-d", &reference(id)])
        .output();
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
    let name = String::from_utf8_lossy(&message.stdout)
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
            git(&open.path).args(["status", "--porcelain"]),
            "inspect the checkout",
        )?;
        if status.stdout.is_empty() && behind(&open.head)? {
            checked(
                git(&open.path).args(["merge", "--ff-only", "--quiet", &parent]),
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
    if commit(checkout, &format!("{snapshot}^{{tree}}"))?
        != commit(checkout, &format!("{parent}^{{tree}}"))?
    {
        // The index then returns to the commit, which leaves the changes uncommitted.
        for args in [
            &["read-tree", "--reset", "-u", snapshot.as_str()][..],
            &["reset", "--quiet"],
        ] {
            checked(git(&tree.path).args(args), "apply uncommitted changes")?;
        }
    }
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
    })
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
    let prepared = (|| -> Result<String> {
        ensure!(
            !config.work && !peer.work,
            "work profiles do not exchange projects"
        );
        let offered = |project: Option<&ProjectKey>| {
            dirs.offer(&peer.device, &snapshot)?
                .filter(|offer| project.is_none_or(|project| offer.project == *project))
                .context("that snapshot is not on offer")
        };
        Ok(match &action {
            Action::Fetch(project) => {
                let linked = config.projects.iter().find(|linked| linked.key == *project);
                linked.context(NOT_LINKED)?.path.clone()
            }
            Action::Upload(project) => offered(Some(project))?.checkout,
            Action::Install(project, path) => {
                let linked = config.projects.iter().find(|linked| linked.key == *project);
                let repository = worktree::discover(Path::new(&linked.context(NOT_LINKED)?.path))?;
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
    })();
    let deadline = Instant::now() + timing.handshake;
    let checkout = match prepared {
        Ok(checkout) => checkout,
        Err(error) => {
            stream.send(&Outcome::of(Err(error)).line()?, deadline, None)?;
            return Ok(());
        }
    };
    let checkout = Path::new(&checkout);
    if let Action::Report(outcome) = &action {
        // The caller hangs up as soon as it reads the answer.
        dirs.write_result(&snapshot, outcome)?;
    }
    stream.send(READY, deadline, None)?;
    if let Action::Report(_) = action {
        return Ok(());
    }
    let (mut input, mut output) = stream
        .into_inner()
        .context("the peer sent data before the transfer")?;
    match action {
        Action::Fetch(_) => {
            let outcome = Outcome::of(
                fetch(checkout, &snapshot, &input, &output)
                    .and_then(|()| land(checkout, &snapshot)),
            );
            output.write_all(&outcome.line()?)?;
            Ok(())
        }
        Action::Install(..) => {
            let installed = read_chat(&mut input)
                .and_then(|files| crate::chat_transfer::unpack(&files, checkout));
            let line = match installed {
                Ok(resume) => {
                    let installed = serde_json::json!({"type":"installed", "resume":resume});
                    let mut line = serde_json::to_vec(&installed)?;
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

/// Sends a chat to the peer for its checkout at `path`. Returns what reopens the chat there.
fn send_chat(
    config: &Config,
    peer: &Peer,
    project: &ProjectKey,
    id: &SnapshotId,
    path: &str,
    files: &[(String, Vec<u8>)],
    timing: Timing,
) -> Result<String> {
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
        Reply::Installed { resume } if resume_valid(&resume) => Ok(resume),
        Reply::Failed { reason } => bail!("{}", printable(&reason, MAX_TEXT)),
        _ => bail!("the peer did not confirm the chat"),
    }
}

/// Fetches the chat that the peer offered with a snapshot and installs it for `path` here.
fn fetch_chat(
    config: &Config,
    peer: &Peer,
    id: &SnapshotId,
    path: &str,
    timing: Timing,
) -> Result<String> {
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
    let files = read_chat(&dialed.input)?;
    drop(dialed);
    crate::chat_transfer::unpack(&files, Path::new(path))
}

/// Why a chat is missing from a checkout that landed at `path`.
fn without_chat(path: &str) -> String {
    format!("the checkout landed at {path}, but its chat could not be opened there")
}

fn offer(
    dirs: &Dirs,
    peer: &Peer,
    project: Project,
    id: &SnapshotId,
    chat: Option<&[(String, Vec<u8>)]>,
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
                    project: project.key,
                    checkout: project.path,
                    chat: chat.is_some(),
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
    timing: Timing,
) -> Result<Sent> {
    let config = dirs.config()?.context("run crit link init first")?;
    let peer = config
        .peers
        .iter()
        .find(|peer| chosen(peer))
        .context("no peer with that label")?;
    ensure!(
        !config.work && !peer.work,
        "work profiles do not exchange projects"
    );
    let checkout = worktree::discover(path)?.root;
    let project = projects::identify(&checkout)?;
    let name = projects::name(&project.path).to_owned();
    let files = match chat {
        Some((kind, resume)) => {
            // The chat is installed for the top folder of the checkout it lands in.
            ensure!(
                fs::canonicalize(path)? == fs::canonicalize(&checkout)?,
                "the agent runs in a subfolder of its checkout, where its chat cannot follow"
            );
            Some(crate::chat_transfer::pack(kind, resume, path)?)
        }
        None => None,
    };
    let id = SnapshotId::random()?;
    snapshot(&checkout, &id)?;
    let outcome = if peer.command.is_some() {
        push(&config, peer, &checkout, &project.key, &id, timing).and_then(|outcome| {
            match (outcome, &files) {
                (Outcome::Landed { path, branch, .. }, Some(files)) => {
                    let resume = send_chat(&config, peer, &project.key, &id, &path, files, timing)
                        .with_context(|| without_chat(&path))?;
                    Ok(Outcome::Landed {
                        path,
                        branch,
                        resume: Some(resume),
                    })
                }
                (outcome, _) => Ok(outcome),
            }
        })
    } else {
        offer(dirs, peer, project, &id, files.as_deref())
    };
    discard(&checkout, &id);
    Ok(Sent {
        project: name,
        outcome: outcome.with_context(|| format!("sending to {}", peer.label))?,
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
    ensure!(!config.work && !peer.work, "link refused");
    let outcome = Outcome::of((|| {
        let linked = config.projects.iter().find(|linked| linked.key == *project);
        let checkout = Path::new(&linked.context(NOT_LINKED)?.path);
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
            bail!("the offer was withdrawn");
        };
        fetch(checkout, id, &dialed.input, &dialed.output)?;
        drop(dialed);
        match land(checkout, id)? {
            Outcome::Landed { path, branch, .. } if chat => {
                let resume = fetch_chat(&config, peer, id, &path, timing)
                    .with_context(|| without_chat(&path))?;
                Ok(Outcome::Landed {
                    path,
                    branch,
                    resume: Some(resume),
                })
            }
            landed => Ok(landed),
        }
    })());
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
    let child = std::env::current_exe().and_then(|crit| {
        Command::new(crit)
            .args(["link", "pull"])
            .args([device.to_string(), project.to_string(), id.to_string()])
            .args(chat.then_some("chat"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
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
        // What follows a chat on its connection is left unread.
        wire.extend_from_slice(b"{\"type\":\"next\"}\n");
        let mut input = &wire[..];
        assert_eq!(read_chat(&mut input).unwrap(), files);
        assert_eq!(input, b"{\"type\":\"next\"}\n");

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
            assert!(read_chat(wire.as_bytes()).is_err(), "{index}");
        }

        // A stream that ends early is an error, not a shorter chat.
        wire.truncate(wire.len() - b"{\"type\":\"next\"}\n".len() - 3);
        assert!(read_chat(&wire[..]).is_err());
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
