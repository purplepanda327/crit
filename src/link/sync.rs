//! Copies a checkout's commits and uncommitted changes into a peer's linked checkout.
//!
//! The end that holds the snapshot runs `git upload-pack`, which shows that snapshot and
//! nothing else of the repository; the other end fetches it. Only the peer that paired with a
//! command can open a connection, so the other peer offers its snapshot over the status
//! session and the first one pulls it.

use super::{
    DeviceId, SnapshotId,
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
const NOT_LINKED: &str =
    "the project is not linked on that device; run crit link project in its checkout there";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Outcome {
    Landed { path: String, branch: String },
    Failed { reason: String },
}

impl Outcome {
    fn of(result: Result<Self>) -> Self {
        result.unwrap_or_else(|error| {
            let mut reason: String = format!("{error:#}")
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            let mut end = reason.len().min(MAX_TEXT);
            while !reason.is_char_boundary(end) {
                end -= 1;
            }
            reason.truncate(end);
            Self::Failed { reason }
        })
    }

    /// A peer's outcome is printed to a terminal.
    pub fn valid(&self) -> bool {
        let text = |text: &str| text.len() <= MAX_TEXT && !text.chars().any(char::is_control);
        match self {
            Self::Landed { path, branch } => text(path) && text(branch),
            Self::Failed { reason } => text(reason),
        }
    }

    fn line(&self) -> Result<Vec<u8>> {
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
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Reply {
    Ready,
    Landed {
        path: String,
        branch: String,
    },
    Failed {
        reason: String,
    },
    #[serde(other)]
    Refused,
}

impl Reply {
    fn outcome(self) -> Option<Outcome> {
        let outcome = match self {
            Self::Landed { path, branch } => Outcome::Landed { path, branch },
            Self::Failed { reason } => Outcome::Failed { reason },
            Self::Ready | Self::Refused => return None,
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

fn duplicate(fd: &impl AsRawFd) -> io::Result<OwnedFd> {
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
    let (input, mut output) = stream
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
        _ => upload(
            checkout,
            &snapshot,
            duplicate(&input)?.into(),
            duplicate(&output)?.into(),
        ),
    }
}

struct Dialed {
    _child: DialChild,
    input: File,
    output: File,
}

fn dial(peer: &Peer, request: &Request<'_>, timing: Timing) -> Result<(Dialed, Reply)> {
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
    let reply = read_reply(&dialed.input, Instant::now() + timing.handshake)?;
    Ok((dialed, reply))
}

/// Reads one line and nothing after it: what follows belongs to Git.
fn read_reply(mut input: &File, deadline: Instant) -> Result<Reply> {
    let mut line = Vec::new();
    loop {
        let mut fds = [libc::pollfd {
            fd: input.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        ensure!(ready(&mut fds, deadline)?, "the peer did not answer");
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

fn offer(dirs: &Dirs, peer: &Peer, project: Project, id: &SnapshotId) -> Result<Outcome> {
    dirs.write_offer(
        &peer.device,
        id,
        &Offer {
            project: project.key,
            checkout: project.path,
        },
    )?;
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

/// Sends the checkout at `path` to the peer's linked checkout of the same project.
pub(super) fn send(dirs: &Dirs, label: &str, path: &Path, timing: Timing) -> Result<String> {
    let config = dirs.config()?.context("run crit link init first")?;
    let peer = config
        .peers
        .iter()
        .find(|peer| peer.label == label)
        .context("no peer with that label")?;
    ensure!(
        !config.work && !peer.work,
        "work profiles do not exchange projects"
    );
    let checkout = worktree::discover(path)?.root;
    let project = projects::identify(&checkout)?;
    let name = projects::name(&project.path).to_owned();
    let id = SnapshotId::random()?;
    snapshot(&checkout, &id)?;
    let outcome = if peer.command.is_some() {
        push(&config, peer, &checkout, &project.key, &id, timing)
    } else {
        offer(dirs, peer, project, &id)
    };
    discard(&checkout, &id);
    match outcome.with_context(|| format!("sending to {label}"))? {
        Outcome::Landed { path, branch } => {
            Ok(format!("Sent {name} to {label}: {path} (branch {branch})"))
        }
        Outcome::Failed { reason } => bail!("{label}: {reason}"),
    }
}

/// Fetches a snapshot that `device` offered, lands it, and tells that peer how it went.
pub(super) fn pull(
    dirs: &Dirs,
    device: &DeviceId,
    project: &ProjectKey,
    id: &SnapshotId,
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
        land(checkout, id)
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
        let Outcome::Landed { path, branch } = land(receiver, &id).unwrap() else {
            panic!("landing failed");
        };
        assert_eq!(run(receiver, &["for-each-ref", "refs/crit"]), "");
        (path.into(), branch, id.to_string())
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
