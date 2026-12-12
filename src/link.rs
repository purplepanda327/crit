pub(crate) mod auto;
mod connect;
mod ownership;
mod projects;
mod protocol;
mod requests;
mod runtime;
mod store;
pub(crate) mod stream;
mod sync;
mod transport;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, OsString},
    fmt,
    io::{self, Write},
    os::fd::AsFd,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    time::SystemTime,
};

pub use ownership::HandoffClaim;
pub(crate) use projects::{ProjectKey, checkout_key};
use requests::{Answer, Note};
pub use runtime::Runtime;
pub(crate) use runtime::WorkCheckouts;
use store::Dirs;

macro_rules! id {
    ($name:ident) => {
        #[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl TryFrom<String> for $name {
            type Error = anyhow::Error;

            fn try_from(value: String) -> Result<Self> {
                ensure!(valid_hex(&value, 32), "invalid {}", stringify!($name));
                Ok(Self(value))
            }
        }

        impl FromStr for $name {
            type Err = anyhow::Error;

            fn from_str(value: &str) -> Result<Self> {
                value.to_owned().try_into()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id!(DeviceId);
id!(JobId);
id!(SnapshotId);
id!(RequestId);

impl SnapshotId {
    fn random() -> Result<Self> {
        Ok(Self(store::random_hex::<16>()?))
    }
}

impl RequestId {
    pub(crate) fn job_id(&self) -> JobId {
        JobId(self.0.clone())
    }

    pub(crate) fn random() -> Result<Self> {
        Ok(Self(store::random_hex::<16>()?))
    }
}

impl JobId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub fn random() -> Result<Self> {
        Ok(Self(store::random_hex::<16>()?))
    }

    pub fn valid(value: &str) -> bool {
        valid_hex(value, 32)
    }
}

fn valid_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `text` on one line of at most `max` bytes, for a terminal or a dialog.
fn printable(text: &str, max: usize) -> String {
    let mut text: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Running,
    Waiting,
    Idle,
    Stopped,
}

impl JobState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Stopped => "stopped",
        }
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// An absent description is allowed; a present null is not a string.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

// Wire summaries drop unknown fields, whereas Crit's own files are strict.
macro_rules! summary {
    ($(#[$attr:meta])* $name:ident) => {
        $(#[$attr])*
        pub struct $name {
            pub id: JobId,
            pub state: JobState,
            pub work: bool,
            #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
            pub description: Option<String>,
        }
    };
}

summary!(
    #[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    Summary
);
summary!(
    #[derive(Deserialize)]
    WireSummary
);

impl From<WireSummary> for Summary {
    fn from(job: WireSummary) -> Self {
        let WireSummary {
            id,
            state,
            work,
            description,
        } = job;
        Self {
            id,
            state,
            work,
            description,
        }
    }
}

pub type Published = Summary;

#[derive(Debug, PartialEq, Eq)]
pub struct PeerView {
    pub device: DeviceId,
    pub label: String,
    pub work: bool,
    pub work_trusted: bool,
    pub reachable: bool,
    pub jobs: Vec<Summary>,
}

pub(crate) fn allows_job(
    local_work: bool,
    peer_work: bool,
    work_trusted: bool,
    job_work: bool,
) -> bool {
    work_trusted || (!local_work && !peer_work && !job_work)
}

impl PeerView {
    fn row_text(&self, job: &Summary) -> String {
        if self.reachable {
            format!("{} · {}", self.label, job.state)
        } else {
            format!("Waiting for {}", self.label)
        }
    }
}

/// Reads status files without starting a publisher or making connections.
pub fn view(config_dir: &Path, state_dir: &Path, now: SystemTime) -> Result<Vec<PeerView>> {
    let dirs = Dirs::new(config_dir, state_dir);
    let Some(config) = dirs.config()? else {
        return Ok(Vec::new());
    };
    dirs.view(&config, now, protocol::Timing::DEFAULT.stale)
}

/// A personal peer that holds a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    pub device: DeviceId,
    pub label: String,
    pub reachable: bool,
    pub(crate) capacity: Option<Capacity>,
}

impl Host {
    pub(crate) fn accepts_jobs(&self) -> bool {
        self.reachable && self.capacity.is_none_or(|capacity| capacity.cpus > 0)
    }
}

/// A score for placing one more agent. Capacity is advertised only by personal peers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Capacity {
    cpus: u16,
    busy: usize,
}

impl Capacity {
    pub(crate) fn cpus() -> u16 {
        std::thread::available_parallelism()
            .map(|n| n.get().min(u16::MAX as usize) as u16)
            .unwrap_or(1)
    }

    pub(crate) fn new(cpus: u16, jobs: &[Summary]) -> Self {
        Self {
            cpus,
            busy: jobs
                .iter()
                .filter(|job| job.state == JobState::Running)
                .count(),
        }
    }

    fn compare_load(self, other: Self) -> std::cmp::Ordering {
        ((self.busy as u64 + 1) * u64::from(other.cpus))
            .cmp(&((other.busy as u64 + 1) * u64::from(self.cpus)))
    }
}

/// A returning device can host new work without moving running jobs. With equal
/// projected load prefer local execution, then the lowest stable peer ID.
pub(crate) fn execution_host(hosts: &[Host], local: Option<Capacity>) -> Option<&Host> {
    let (peer, capacity) = hosts
        .iter()
        .filter(|h| h.reachable)
        .filter_map(|h| Some((h, h.capacity.filter(|c| c.cpus > 0)?)))
        .min_by(|(a, left), (b, right)| {
            left.compare_load(*right)
                .then_with(|| a.device.cmp(&b.device))
        })?;
    local
        .is_none_or(|here| capacity.compare_load(here).is_lt())
        .then_some(peer)
}

/// Where a sent checkout landed on a peer, and what reopens the chat that went with it there.
#[derive(Debug)]
pub struct Landed {
    pub path: String,
    pub checkpoint: Option<SnapshotId>,
    /// The source's native writer stays fenced until the UI commits the ownership release.
    pub(crate) writer_guard: Option<std::fs::File>,
}

/// What a peer asks of this profile's window, or answers it.
#[derive(Debug)]
pub enum Inbound {
    /// Start `program` in `path`, which the peer says is a checkout of the project whose main
    /// checkout here is `checkout`.
    Start {
        request: RequestId,
        device: DeviceId,
        checkout: PathBuf,
        path: PathBuf,
        program: String,
        resume: Option<String>,
    },
    /// Move the job to the peer that asks.
    Move {
        request: RequestId,
        device: DeviceId,
        job: JobId,
    },
    /// Show the job's terminal to a viewer of that size on the peer that asks. The stream that
    /// carries it is named after the request.
    View {
        request: RequestId,
        device: DeviceId,
        job: JobId,
        rows: u16,
        cols: u16,
        native_size: Option<(u16, u16)>,
        viewer_dials: bool,
    },
    Close {
        request: RequestId,
        device: DeviceId,
        job: JobId,
        view: RequestId,
    },
    Answer {
        request: RequestId,
        device: DeviceId,
        ok: bool,
        text: String,
    },
}

/// Idle windows only stat the ledger directory. A changed ownership record triggers a rescan.
pub(crate) struct PendingHandoffs {
    revision: store::Watch,
    pending: Option<Vec<JobId>>,
}

impl PendingHandoffs {
    pub(crate) fn new(requests: &Requests) -> Self {
        Self {
            revision: requests.dirs.watch_ownership(),
            pending: None,
        }
    }

    pub(crate) fn read(&mut self, requests: &Requests) -> Result<&[JobId]> {
        if self.revision.changed()? {
            self.pending = None;
        }
        if self.pending.is_none() {
            self.pending = Some(requests.pending_handoffs()?);
        }
        Ok(self.pending.as_deref().unwrap())
    }
}

/// A window's side of the requests that paired profiles make of each other.
#[derive(Clone)]
pub struct Requests {
    dirs: Dirs,
}

impl Requests {
    pub fn new(config_dir: &Path, state_dir: &Path) -> Self {
        Self {
            dirs: Dirs::new(config_dir, state_dir),
        }
    }

    pub(crate) fn drain_lease(&self) -> Result<std::fs::File> {
        self.dirs.drain_lease()
    }

    /// The eligible peers that linked the project whose main checkout here is `checkout`.
    /// An error says what is missing before any device can host the project.
    pub fn hosts(&self, checkout: &Path) -> Result<Vec<Host>> {
        let config = self.dirs.config()?.context("run crit link init first")?;
        let project = config
            .projects
            .iter()
            .find(|linked| Path::new(&linked.path) == checkout)
            .context("this project is not linked; run crit link project in its checkout")?;
        let hosts = self.dirs.holders(
            &config,
            &project.key,
            SystemTime::now(),
            protocol::Timing::DEFAULT.stale,
        )?;
        ensure!(
            !hosts.is_empty(),
            "no paired device has linked this project; run crit link project in its checkout there"
        );
        Ok(hosts)
    }

    fn post(&self, device: &DeviceId, note: Note) -> Result<()> {
        self.dirs.post(device, note, SystemTime::now())
    }

    pub(crate) fn authorize_local_job(
        &self,
        device: &DeviceId,
        job: &JobId,
        main_checkout: Option<&Path>,
    ) -> Result<()> {
        let config = self.dirs.config()?.context("link is not initialized")?;
        let peer = config
            .peers
            .iter()
            .find(|p| &p.device == device)
            .context("device is no longer paired")?;
        if self.dirs.work_ready(peer)? {
            return Ok(());
        }
        ensure!(
            !config.work && !peer.work,
            "this device cannot control a work terminal"
        );
        let personal_checkout = |path: &Path| {
            if config
                .work_projects
                .iter()
                .any(|p| path.starts_with(&p.path))
            {
                return false;
            }
            match checkout_key(path) {
                Ok(Some(key)) => !config.project_is_work(&key),
                Ok(None) => true,
                Err(_) => false,
            }
        };
        ensure!(
            !ownership::is_work_job(&self.dirs, job)?
                && (config.work_projects.is_empty() || main_checkout.is_none_or(personal_checkout)),
            "this device cannot control this work chat"
        );
        Ok(())
    }

    /// Asks the window on `device` to start `program` in the project whose main checkout here
    /// is `checkout`: in `path` there, or in its main checkout there. `resume` reopens a chat
    /// that device holds.
    pub fn start(
        &self,
        device: &DeviceId,
        checkout: &Path,
        path: Option<&str>,
        program: &str,
        resume: Option<&str>,
    ) -> Result<RequestId> {
        let config = self.dirs.config()?.context("run crit link init first")?;
        let project = config
            .projects
            .iter()
            .find(|linked| Path::new(&linked.path) == checkout)
            .context("this project is not linked; run crit link project in its checkout")?;
        let peer = config
            .peers
            .iter()
            .find(|peer| &peer.device == device)
            .context("device is no longer paired")?;
        ensure!(
            config.can_share_project(peer, &project.key)
                && ((!config.work && !peer.work) || self.dirs.work_ready(peer)?),
            "this device cannot start agents in this project"
        );
        let request = RequestId::random()?;
        let note = Note::Start(requests::Start {
            request: request.clone(),
            project: project.key.clone(),
            path: path.map(str::to_owned),
            program: program.to_owned(),
            resume: resume.map(str::to_owned),
        });
        ensure!(note.valid(), "the request does not fit a link message");
        self.post(device, note)?;
        Ok(request)
    }

    /// Asks the window on `device` to move its job here.
    pub fn fetch(&self, device: &DeviceId, job: &JobId) -> Result<RequestId> {
        self.authorize_remote_job(device, job)?;
        let request = RequestId::random()?;
        self.post(
            device,
            Note::Move(requests::Move {
                request: request.clone(),
                job: job.clone(),
            }),
        )?;
        Ok(request)
    }

    pub fn close_view(
        &self,
        device: &DeviceId,
        job: &JobId,
        view: &RequestId,
    ) -> Result<RequestId> {
        let now = SystemTime::now();
        let peer = self.authorize_remote_job(device, job)?;
        ensure!(
            peer.reachable,
            "{} is disconnected. Reopen the chat when it reconnects.",
            peer.label
        );
        let request = RequestId::random()?;
        self.dirs.post(
            device,
            Note::Close(requests::Close {
                request: request.clone(),
                job: job.clone(),
                view: view.clone(),
            }),
            now,
        )?;
        Ok(request)
    }

    fn authorize_remote_job(&self, device: &DeviceId, job: &JobId) -> Result<PeerView> {
        let config = self
            .dirs
            .config()?
            .context("Linked devices are unavailable")?;
        let peer = self
            .dirs
            .view(&config, SystemTime::now(), protocol::Timing::DEFAULT.stale)?
            .into_iter()
            .find(|p| &p.device == device)
            .context("The host is no longer paired.")?;
        // A successful remote start returns the job ID before the next inventory.
        // Its owner checks the actual pane and checkout before opening the terminal.
        let work = peer.jobs.iter().any(|row| &row.id == job && row.work);
        ensure!(
            allows_job(config.work, peer.work, peer.work_trusted, work),
            "Work jobs stay on approved devices."
        );
        Ok(peer)
    }

    /// Tells `device` how its request went. A request may be answered more than once: accepted
    /// first, and failed later.
    pub fn answer(
        &self,
        device: &DeviceId,
        request: &RequestId,
        ok: bool,
        text: &str,
    ) -> Result<()> {
        self.post(device, Note::Result(Answer::new(request.clone(), ok, text)))
    }

    /// Withdraws a request that has not left this device.
    pub fn retract(&self, device: &DeviceId, request: &RequestId) {
        self.dirs.retract(device, request);
    }

    /// Answers go to their requester, starts to the elected window, and job-specific
    /// requests only to the window that owns the named job.
    pub fn inbox(
        &self,
        accepts_starts: bool,
        owns_job: impl Fn(&JobId) -> bool,
        mine: impl Fn(&RequestId) -> bool,
    ) -> Result<Vec<Inbound>> {
        let Some(config) = self.dirs.config()? else {
            return Ok(Vec::new());
        };
        let now = SystemTime::now();
        let mut inbound = Vec::new();
        for peer in config
            .peers
            .iter()
            .filter(|peer| peer.can_control(config.work))
        {
            let wanted = |note: &Note| match note {
                Note::Result(answer) => mine(&answer.request),
                Note::Start(_) => accepts_starts,
                Note::Move(moved) => owns_job(&moved.job),
                Note::View(view) => owns_job(&view.job),
                Note::Close(close) => owns_job(&close.job),
            };
            for note in self.dirs.take_inbox(&peer.device, now, wanted)? {
                let device = peer.device.clone();
                inbound.push(match note {
                    Note::Start(start) => {
                        let linked = config.projects.iter().find(|linked| {
                            linked.key == start.project
                                && config.can_share_project(peer, &linked.key)
                        });
                        let mutual = (!config.work && !peer.work) || self.dirs.work_ready(peer)?;
                        let Some(linked) = linked.filter(|_| mutual) else {
                            self.answer(&device, &start.request, false, sync::NOT_LINKED)?;
                            continue;
                        };
                        Inbound::Start {
                            request: start.request,
                            device,
                            checkout: PathBuf::from(&linked.path),
                            path: PathBuf::from(start.path.as_deref().unwrap_or(&linked.path)),
                            program: start.program,
                            resume: start.resume,
                        }
                    }
                    Note::Move(moved) => Inbound::Move {
                        request: moved.request,
                        device,
                        job: moved.job,
                    },
                    Note::View(view) => Inbound::View {
                        request: view.request,
                        device,
                        job: view.job,
                        rows: view.rows,
                        cols: view.cols,
                        native_size: view.native_size,
                        viewer_dials: view.viewer_dials,
                    },
                    Note::Close(close) => Inbound::Close {
                        request: close.request,
                        device,
                        job: close.job,
                        view: close.view,
                    },
                    Note::Result(answer) => Inbound::Answer {
                        device,
                        request: answer.request,
                        ok: answer.ok,
                        text: answer.text,
                    },
                });
            }
        }
        Ok(inbound)
    }

    /// Sends the checkout that holds `cwd` to `device`, with the chat `(agent, identity)` of
    /// the agent that runs there. Waits for it to land: call it off the UI thread. The work
    /// happens in a process of its own, as a window's panes would inherit the connection
    /// that Git reads until its last writer closes it.
    pub fn offload(device: &DeviceId, cwd: &Path, chat: Option<(&str, &str)>) -> Result<Landed> {
        Self::offload_to(device, cwd, chat, None)
    }

    /// Stages a stopped job's checkout and chat, bound to its current ownership generation.
    pub fn offload_job(
        device: &DeviceId,
        cwd: &Path,
        job: &JobId,
        kind: &str,
        resume: &str,
        interrupted: bool,
        label: Option<&str>,
    ) -> Result<Landed> {
        Self::offload_to(
            device,
            cwd,
            Some((kind, resume)),
            Some(ownership::Moving {
                job,
                interrupted,
                label,
            }),
        )
    }

    fn offload_to(
        device: &DeviceId,
        cwd: &Path,
        chat: Option<(&str, &str)>,
        job: Option<ownership::Moving<'_>>,
    ) -> Result<Landed> {
        let mut command = Command::new(crate::platform::running_executable()?);
        command
            .args([crate::CURRENT_BUILD_ARG, "link", "offload"])
            .arg(device.to_string())
            .arg(cwd);
        if let Some((agent, identity)) = chat {
            command.args([agent, identity]);
        }
        if let Some(moving) = job {
            command.arg(moving.job.to_string());
            if moving.interrupted {
                command.arg("interrupted");
            }
            if let Some(label) = moving.label {
                command.args(["--label", label]);
            }
        }
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("could not start the transfer")?;
        let outcome = serde_json::from_slice(&output.stdout)
            .ok()
            .filter(sync::Outcome::valid)
            .context("the transfer ended without a result")?;
        match outcome {
            sync::Outcome::Landed {
                path, checkpoint, ..
            } => Ok(Landed {
                path,
                checkpoint,
                writer_guard: None,
            }),
            sync::Outcome::Failed { reason } => bail!("{reason}"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ProjectView {
    /// This profile's checkout, when the project is linked here.
    path: Option<String>,
    /// Every personal peer's label, with its checkout when it linked the project.
    peers: Vec<(String, Option<String>)>,
}

/// A managed Codex pane in one of these checkouts needs its own stoppable writer.
pub(crate) fn portable_checkout(cwd: &Path) -> bool {
    let read = || -> Result<bool> {
        let settings = crate::settings::Settings::path()?;
        let dirs = Dirs::new(
            settings.parent().unwrap(),
            &crate::restore::state_directory()?,
        );
        let Some(config) = dirs.config()? else {
            return Ok(false);
        };
        if config.projects.is_empty() {
            return Ok(false);
        }
        let actual = projects::identify(cwd)?;
        Ok(config.projects.contains(&actual))
    };
    read().unwrap_or(false)
}

fn class(work: bool) -> &'static str {
    if work { "work" } else { "personal" }
}

fn profile_dirs() -> Result<Dirs> {
    let config = crate::settings::Settings::path()?;
    let config = config.parent().context("settings path has no parent")?;
    Ok(Dirs::new(config, &crate::restore::state_directory()?))
}

pub fn cli(args: &[OsString]) -> Result<()> {
    use profile_dirs as dirs;
    let mut args = args
        .iter()
        .map(|arg| arg.to_str().context("link arguments must be UTF-8"));
    match args.next().transpose()? {
        Some("connect") => connect::dial(&dirs()?, args.collect::<Result<Vec<_>>>()?),
        Some("__ssh-setup-v1") if args.len() == 0 => connect::receive(&dirs()?),
        Some("__ssh-retire-v1") if args.len() == 0 => connect::retire(&dirs()?),
        Some("serve") if args.len() == 0 => {
            let input = io::stdin().as_fd().try_clone_to_owned()?;
            let output = io::stdout().as_fd().try_clone_to_owned()?;
            let stream =
                transport::Stream::new(std::fs::File::from(input), std::fs::File::from(output))?;
            protocol::serve(
                dirs().ok().as_ref(),
                stream,
                protocol::Timing::DEFAULT,
                SystemTime::now,
            )
        }
        None | Some("status") if args.len() == 0 => {
            let dirs = dirs()?;
            let Some(config) = dirs.config()? else {
                println!("not initialized");
                return Ok(());
            };
            println!("{} {}", class(config.work), config.device);
            for peer in dirs.view(&config, SystemTime::now(), protocol::Timing::DEFAULT.stale)? {
                let connection = if peer.reachable {
                    "connected"
                } else {
                    "unreachable"
                };
                println!("{} ({}): {connection}", peer.label, class(peer.work));
                for job in &peer.jobs {
                    print!("{} {}", job.id, peer.row_text(job));
                    if let Some(description) = &job.description {
                        print!(": {description}");
                    }
                    println!();
                }
            }
            for project in dirs.projects(&config)? {
                let known = project
                    .path
                    .as_deref()
                    .or_else(|| project.peers.iter().find_map(|(_, path)| path.as_deref()));
                println!(
                    "project {}: {}",
                    projects::name(known.unwrap_or_default()),
                    project.path.as_deref().unwrap_or("not linked here")
                );
                for (label, path) in &project.peers {
                    println!("  {label}: {}", path.as_deref().unwrap_or("not linked"));
                }
            }
            auto::print_status(&dirs)?;
            Ok(())
        }
        Some("init") => {
            let work = match (args.next().transpose()?, args.len()) {
                (None, 0) => false,
                (Some("--work"), 0) => true,
                _ => bail!("usage: crit link init [--work]"),
            };
            dirs()?.init(work, hostname)?;
            // A window that is already open decided at startup not to publish.
            println!(
                "Linked this {} profile. Crit publishes its jobs from its next start.",
                class(work)
            );
            Ok(())
        }
        Some("invite") if args.len() == 1 => {
            let label = args.next().unwrap()?;
            println!("{}", dirs()?.invite(label, SystemTime::now())?);
            Ok(())
        }
        Some("pair") => {
            let label = args.next().transpose()?.context("pair requires a label")?;
            ensure!(
                args.next().transpose()? == Some("--code"),
                "pair requires --code CODE"
            );
            let code = args.next().transpose()?.context("pair requires a code")?;
            let command = match args.next().transpose()? {
                Some("--ssh") if args.len() == 1 => {
                    let dest = args.next().unwrap()?;
                    ensure!(
                        !dest.is_empty() && !dest.starts_with('-'),
                        "invalid SSH destination"
                    );
                    transport::ssh_command(dest)
                        .into_iter()
                        .map(str::to_owned)
                        .collect()
                }
                Some("--") => args
                    .map(|arg| arg.map(str::to_owned))
                    .collect::<Result<_>>()?,
                _ => bail!("pair requires --ssh DEST or -- PROGRAM [ARGS...]"),
            };
            protocol::pair(
                &dirs()?,
                label,
                code,
                command,
                protocol::Timing::DEFAULT,
                SystemTime::now,
            )
        }
        Some("unpair") if args.len() == 1 => dirs()?.unpair(args.next().unwrap()?),
        Some("trust-work") if args.len() == 0 => {
            let dirs = dirs()?;
            let config = dirs.config()?.context("run crit link init first")?;
            for peer in &config.peers {
                let state = if dirs.work_ready(peer)? {
                    "trusted on both devices"
                } else if peer.work_trusted {
                    "allowed here, waiting for peer"
                } else {
                    "work access off"
                };
                println!("{}: {state}", peer.label);
            }
            Ok(())
        }
        Some("trust-work") => {
            const USAGE: &str = "usage: crit link trust-work [--remove] LABEL";
            let first = args.next().transpose()?.context(USAGE)?;
            let remove = first == "--remove";
            let label = if remove {
                args.next().transpose()?.context(USAGE)?
            } else {
                first
            };
            ensure!(args.len() == 0, USAGE);
            dirs()?.trust_work(label, !remove)?;
            println!(
                "{}",
                if remove {
                    "Work access removed."
                } else {
                    "Work access allowed on this end of the pairing."
                }
            );
            Ok(())
        }
        Some("send") => {
            const USAGE: &str = "usage: crit link send LABEL [PATH]";
            let label = args.next().transpose()?.context(USAGE)?;
            let path = args.next().transpose()?.unwrap_or(".");
            ensure!(args.len() == 0, USAGE);
            let sent = sync::send(
                &dirs()?,
                |peer| peer.label == label,
                Path::new(path),
                None,
                None,
                protocol::Timing::DEFAULT,
            )?;
            match sent.outcome {
                sync::Outcome::Landed { path, branch, .. } => {
                    println!("Sent {} to {label}: {path} (branch {branch})", sent.project);
                }
                sync::Outcome::Failed { reason } => bail!("{label}: {reason}"),
            }
            Ok(())
        }
        // Started by a window to send a checkout, and the chat of an agent in it, to a peer.
        Some("offload") if matches!(args.len(), 2 | 4..=8) => {
            let mut next = || args.next().unwrap();
            let device: DeviceId = next()?.parse()?;
            let path = next()?;
            let chat = match args.len() {
                2.. => Some((args.next().unwrap()?, args.next().unwrap()?)),
                _ => None,
            };
            let job: Option<JobId> = args.next().transpose()?.map(str::parse).transpose()?;
            let mut interrupted = false;
            let mut label = None;
            while let Some(flag) = args.next().transpose()? {
                match flag {
                    "interrupted" if !interrupted => interrupted = true,
                    "--label" if label.is_none() => {
                        label = Some(args.next().transpose()?.context("missing pane label")?)
                    }
                    _ => bail!("invalid chat handoff"),
                }
            }
            let sent = dirs().and_then(|dirs| {
                sync::send(
                    &dirs,
                    |peer| peer.device == device,
                    Path::new(path),
                    chat,
                    job.as_ref().map(|job| ownership::Moving {
                        job,
                        interrupted,
                        label,
                    }),
                    protocol::Timing::DEFAULT,
                )
            });
            let outcome = sync::Outcome::of(sent.map(|sent| sent.outcome));
            io::stdout().write_all(&outcome.line()?)?;
            Ok(())
        }
        // Started by a status session when a peer offers a snapshot, with or without a chat.
        Some("pull") if matches!(args.len(), 3 | 4) => {
            let mut next = || args.next().unwrap();
            let (device, project, snapshot) = (next()?, next()?, next()?);
            let chat = match args.next().transpose()? {
                None => false,
                Some("chat") => true,
                Some(_) => bail!("usage: crit link pull DEVICE PROJECT SNAPSHOT [chat]"),
            };
            sync::pull(
                &dirs()?,
                &device.parse()?,
                &project.to_owned().try_into()?,
                &snapshot.parse()?,
                chat,
                protocol::Timing::DEFAULT,
            )
        }
        // Runs in a pane: shows the terminal of a paired device's job.
        Some("view") if args.len() == 2 => {
            let (device, job) = (args.next().unwrap()?, args.next().unwrap()?);
            stream::view(&dirs()?, &device.parse()?, &job.parse()?)
        }
        // Started by a window: its end of the stream that shows one of its panes elsewhere.
        Some("stream") => {
            let mut args = args.peekable();
            let listen = args.next_if(|arg| matches!(arg, Ok("--listen"))).is_some();
            ensure!(
                (2..=4).contains(&args.len()),
                "invalid terminal stream arguments"
            );
            let (device, stream) = (args.next().unwrap()?, args.next().unwrap()?);
            let job = args
                .next()
                .transpose()?
                .map(str::parse::<JobId>)
                .transpose()?;
            let path = args.next().transpose()?.map(Path::new);
            stream::bridge(
                &dirs()?,
                &device.parse()?,
                &stream.parse()?,
                job.as_ref().map(|job| (job, path)),
                listen,
            )
        }
        Some("__autosync") if (2..=65).contains(&args.len()) => {
            let device = args.next().unwrap()?.parse()?;
            let keys = args
                .map(|arg| arg?.to_owned().try_into())
                .collect::<Result<Vec<_>>>()?;
            auto::dial(&dirs()?, &device, &keys)
        }
        Some("project") => {
            let mut remove = false;
            let mut work = false;
            let mut sync = None;
            let mut path = None;
            for arg in args {
                match arg? {
                    "--remove" if !remove && !work && sync.is_none() => remove = true,
                    "--work" if !work && !remove && sync.is_none() => work = true,
                    flag @ ("--sync" | "--no-sync") if !remove && !work && sync.is_none() => {
                        sync = Some(flag == "--sync");
                    }
                    value if path.is_none() && !value.starts_with('-') => path = Some(value),
                    _ => bail!(
                        "usage: crit link project [--work | --remove | --sync | --no-sync] [PATH]"
                    ),
                }
            }
            let path = std::path::absolute(path.unwrap_or("."))?;
            let dirs = dirs()?;
            if let Some(enabled) = sync {
                let status = auto::set(&path, enabled)?;
                if status.enabled {
                    println!("Auto-sync on · {}", status.detail);
                } else {
                    println!("Auto-sync off");
                }
            } else if remove {
                // A checkout that was deleted is still unlinked by the path it was linked at.
                let path = match projects::identify(&path) {
                    Ok(project) => project.path,
                    Err(_) => path
                        .canonicalize()
                        .unwrap_or(path)
                        .into_os_string()
                        .into_string()
                        .ok()
                        .context("a linked project's path must be UTF-8")?,
                };
                if !auto::forget(&dirs, &path)? {
                    dirs.unlink_project(&path)?;
                }
                println!("Unlinked {path}");
            } else {
                let project = projects::identify(&path)?;
                let path = project.path.clone();
                let previous = if work {
                    dirs.link_classified_project(project, true)?
                } else {
                    dirs.link_project(project)?
                };
                match previous {
                    Some(previous) => println!("Linked {path} (was {previous})"),
                    None => println!("Linked {path}"),
                }
            }
            Ok(())
        }
        _ => bail!("usage: crit link [status|init|invite|pair|unpair|trust-work|project|serve]"),
    }
}

/// Run once per OS login. A work identity and its launcher are configured together.
pub fn setup_profile(kind: &str) -> Result<()> {
    let work = match kind {
        "personal" => false,
        "work" => true,
        _ => bail!("usage: crit setup profile personal|work"),
    };
    let dirs = profile_dirs()?;
    dirs.initialize(work, hostname, true)?;
    let path = crate::settings::Settings::path()?;
    crate::settings::Settings::edit(&path, |settings, exists| {
        if work {
            settings.enabled = vec![crate::intent::Agent::OpenCode];
        } else if !exists {
            settings.enabled = crate::intent::Agent::ALL_AGENTS.to_vec();
        }
    })?;
    println!(
        "{} Crit profile ready. Open a new Crit window to use it.",
        class(work)
    );
    Ok(())
}

fn hostname() -> Result<String> {
    let mut host = [0; 256];
    if unsafe { libc::gethostname(host.as_mut_ptr().cast(), host.len()) } != 0 {
        return Err(io::Error::last_os_error()).context("reading hostname");
    }
    Ok(CStr::from_bytes_until_nul(&host)?
        .to_string_lossy()
        .into_owned())
}

/// Local instance name for the UI. Pairing labels identify other hosts and may differ.
pub(crate) fn local_host_name() -> &'static str {
    static NAME: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let configured = crate::settings::Settings::path()
            .ok()
            .and_then(|path| std::fs::read_to_string(path.with_file_name("device-name")).ok());
        display_name(configured.as_deref(), hostname().ok().as_deref())
    });
    &NAME
}

fn display_name(configured: Option<&str>, hostname: Option<&str>) -> String {
    if let Some(name) = configured.map(str::trim)
        && store::label_valid(name).is_ok()
    {
        return name.to_owned();
    }
    let host = hostname.unwrap_or_default().trim();
    let short = if host.parse::<std::net::IpAddr>().is_ok() {
        host
    } else {
        host.split('.').next().unwrap_or_default()
    };
    let short = printable(short, 96);
    if short.trim().is_empty() {
        std::env::consts::OS.to_owned()
    } else {
        short
    }
}

#[cfg(test)]
mod placement_tests {
    use super::*;

    #[test]
    fn local_label_uses_the_profile_name_or_short_hostname() {
        for domain in ["Mac.attlocal.net", "Mac.local", "Mac"] {
            assert_eq!(display_name(Some("MacBook\n"), Some(domain)), "MacBook");
            assert_eq!(display_name(None, Some(domain)), "Mac");
            assert_eq!(display_name(Some("broken\nlabel"), Some(domain)), "Mac");
        }
        assert_eq!(display_name(Some(" "), Some("10.1.2.3")), "10.1.2.3");
        assert_eq!(display_name(None, None), std::env::consts::OS);
    }

    fn host(id: u8, cpus: Option<u16>, busy: usize, reachable: bool) -> Host {
        Host {
            label: format!("Device {id}"),
            device: format!("{id:032x}").parse().unwrap(),
            capacity: cpus.map(|cpus| Capacity { cpus, busy }),
            reachable,
        }
    }

    #[test]
    fn selects_fresh_capacity_and_keeps_a_local_tie() {
        let hosts = [
            host(1, Some(32), 0, false),
            host(2, None, 0, true),
            host(3, Some(0), 0, true),
            host(5, Some(8), 1, true),
            host(4, Some(4), 0, true),
        ];
        assert_eq!(execution_host(&hosts, None), Some(&hosts[4]));
        assert_eq!(
            execution_host(&hosts, Some(Capacity { cpus: 8, busy: 1 })),
            None
        );
        assert_eq!(
            execution_host(&hosts, Some(Capacity { cpus: 8, busy: 2 })),
            Some(&hosts[4])
        );
        assert_eq!(execution_host(&hosts[..3], None), None);
    }
}
