use super::{
    DeviceId, RequestId, SnapshotId, Summary, WireSummary, auto,
    ownership::{self, Grant},
    projects::{self, Project, ProjectKey, WireProject},
    requests::{Answer, Close, Move, Note, Start, View},
    store::{Config, Dirs, Peer, secret_eq},
    stream,
    sync::{self, Outcome},
    transport::{DialChild, Frame, MAX_LINE, Stop, Stream, stopped},
    valid_hex,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    os::fd::AsRawFd,
    sync::{Arc, atomic::AtomicUsize},
    time::{Duration, Instant, SystemTime},
};

pub(super) const VERSION: u64 = 1;
const MAX_JOBS: usize = 256;

#[derive(Clone, Copy)]
pub(super) struct Timing {
    pub handshake: Duration,
    pub heartbeat: Duration,
    pub stale: Duration,
    pub tick: Duration,
    pub retry_min: Duration,
    pub retry_max: Duration,
}

impl Timing {
    pub const DEFAULT: Self = Self {
        handshake: Duration::from_secs(5),
        heartbeat: Duration::from_secs(5),
        stale: Duration::from_secs(15),
        tick: Duration::from_secs(1),
        retry_min: Duration::from_secs(1),
        retry_max: Duration::from_secs(30),
    };
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Incoming {
    Hello {
        version: u64,
        device: DeviceId,
        key: String,
        #[serde(default)]
        handoff: bool,
        #[serde(default)]
        work_access: bool,
    },
    Pair {
        version: u64,
        device: DeviceId,
        work: bool,
        code: String,
    },
    Welcome {
        device: DeviceId,
        work: bool,
        #[serde(default)]
        handoff: bool,
        #[serde(default)]
        work_access: bool,
    },
    Paired {
        device: DeviceId,
        work: bool,
        key: String,
    },
    Jobs {
        jobs: Vec<WireSummary>,
        cpus: Option<u16>,
    },
    Projects {
        projects: Vec<WireProject>,
    },
    Autosync {
        version: u64,
        device: DeviceId,
        key: String,
        project: ProjectKey,
    },
    Autosyncs {
        projects: Vec<ProjectKey>,
        dial: bool,
    },
    Sync {
        version: u64,
        device: DeviceId,
        key: String,
        project: ProjectKey,
        snapshot: SnapshotId,
        send: bool,
    },
    Report {
        version: u64,
        device: DeviceId,
        key: String,
        snapshot: SnapshotId,
        outcome: Outcome,
    },
    Offer {
        project: ProjectKey,
        snapshot: SnapshotId,
        #[serde(default)]
        chat: bool,
    },
    Chat {
        version: u64,
        device: DeviceId,
        key: String,
        snapshot: SnapshotId,
        #[serde(default)]
        project: Option<ProjectKey>,
        #[serde(default)]
        path: Option<String>,
        send: bool,
    },
    Terminal {
        version: u64,
        device: DeviceId,
        key: String,
        stream: RequestId,
    },
    Release {
        grant: Grant,
    },
    Receipt {
        job: super::JobId,
        request: RequestId,
        installed: bool,
    },
    Start(Start),
    Move(Move),
    View(View),
    Close(Close),
    Result(Answer),
    #[serde(other)]
    Unknown,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Outgoing<'a> {
    Hello {
        version: u64,
        device: &'a DeviceId,
        key: &'a str,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        handoff: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        work_access: bool,
    },
    Pair {
        version: u64,
        device: &'a DeviceId,
        work: bool,
        code: &'a str,
    },
    Welcome {
        device: &'a DeviceId,
        work: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        handoff: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        work_access: bool,
    },
    Paired {
        device: &'a DeviceId,
        work: bool,
        key: &'a str,
    },
    Jobs {
        jobs: &'a [Summary],
        #[serde(skip_serializing_if = "Option::is_none")]
        cpus: Option<u16>,
    },
    Projects {
        projects: &'a [Project],
    },
    Autosyncs {
        projects: &'a [ProjectKey],
        dial: bool,
    },
    Release {
        grant: &'a Grant,
    },
    Receipt {
        job: &'a super::JobId,
        request: &'a RequestId,
        installed: bool,
    },
    Offer {
        project: &'a ProjectKey,
        snapshot: &'a SnapshotId,
        /// Whether an agent's chat comes with the snapshot.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        chat: bool,
    },
}

pub(super) fn validate_jobs(jobs: &mut [Summary], work: bool) -> Result<()> {
    ensure!(jobs.len() <= MAX_JOBS, "too many linked jobs");
    validate_inventory(jobs, work)
}

/// Local windows are not a wire frame. Validate all their rows even when their
/// combined inventory exceeds what this protocol version can send in one frame.
pub(super) fn validate_inventory(jobs: &mut [Summary], work: bool) -> Result<()> {
    ensure!(
        jobs.iter().all(|job| {
            (!work || job.work)
                && job.description.as_ref().is_none_or(|description| {
                    description
                        .chars()
                        .enumerate()
                        .all(|(index, ch)| index < 96 && !ch.is_control())
                })
        }),
        "invalid linked job summary"
    );
    jobs.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    ensure!(
        !jobs.windows(2).any(|pair| pair[0].id == pair[1].id),
        "duplicate linked job ID"
    );
    Ok(())
}

fn decode(frame: Frame<'_>) -> Option<Incoming> {
    match frame {
        Frame::Line(bytes) => serde_json::from_slice(bytes).ok(),
        _ => None,
    }
}

fn encode(message: Outgoing<'_>) -> Result<Vec<u8>> {
    line(&message)
}

fn line(message: &impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(message)?;
    ensure!(bytes.len() <= MAX_LINE, "link message exceeds 64 KiB");
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn jobs_frame(jobs: &[Summary], cpus: Option<u16>) -> Result<Vec<u8>> {
    ensure!(jobs.len() <= MAX_JOBS, "too many linked jobs");
    encode(Outgoing::Jobs { jobs, cpus })
}

pub(super) fn pair(
    dirs: &Dirs,
    label: &str,
    code: &str,
    command: Vec<String>,
    timing: Timing,
    now: impl Fn() -> SystemTime,
) -> Result<()> {
    ensure!(valid_hex(code, 32), "link refused");
    let config = dirs.prepare_pair(label, &command, now())?;
    let (_child, mut stream) = DialChild::start(&command)?;
    let deadline = Instant::now() + timing.handshake;
    let request = encode(Outgoing::Pair {
        version: VERSION,
        device: &config.device,
        work: config.work,
        code,
    })?;
    stream
        .send(&request, deadline, None)
        .context("link refused")?;
    let Some(Incoming::Paired { device, work, key }) =
        decode(stream.receive(deadline, None).context("link refused")?)
    else {
        bail!("link refused");
    };
    ensure!(
        device != config.device && valid_hex(&key, 64),
        "link refused"
    );
    dirs.finish_pair(
        Peer {
            device,
            label: label.to_owned(),
            work,
            work_trusted: false,
            key,
            command: Some(command),
        },
        now(),
    )
}

enum Accepted<'a> {
    Session(Vec<u8>, Session<'a>),
    Paired(Vec<u8>),
    Transfer(sync::Accepted<'a>),
    Autosync(&'a Dirs, Peer, ProjectKey),
    Terminal(&'a Dirs, Peer, RequestId),
}

fn authenticate(dirs: &Dirs, device: &DeviceId, key: &str) -> Option<(Config, Peer)> {
    let mut config = dirs.config().ok()??;
    let index = config
        .peers
        .iter()
        .position(|peer| peer.device == *device && secret_eq(&peer.key, key))?;
    let peer = config.peers.swap_remove(index);
    Some((config, peer))
}

pub(super) fn serve<R: Read + AsRawFd, W: Write + AsRawFd>(
    dirs: Option<&Dirs>,
    mut stream: Stream<R, W>,
    timing: Timing,
    now: impl Fn() -> SystemTime,
) -> Result<()> {
    let request = stream
        .receive(Instant::now() + timing.handshake, None)
        .ok()
        .and_then(decode);
    let transfer = |dirs, device, key: String, snapshot, action| {
        let (config, peer) = authenticate(dirs, &device, &key)?;
        Some(Accepted::Transfer(sync::Accepted {
            dirs,
            config,
            peer,
            snapshot,
            action,
        }))
    };
    let accepted = dirs.zip(request).and_then(|(dirs, request)| match request {
        Incoming::Hello {
            version: VERSION,
            device,
            key,
            handoff,
            work_access,
        } => {
            let (config, peer) = authenticate(dirs, &device, &key)?;
            let work_access = work_access && peer.work_trusted;
            let control = (!config.work && !peer.work) || work_access;
            let handoff = handoff && control;
            ownership::negotiated(dirs, &peer, handoff).ok()?;
            let reply = encode(Outgoing::Welcome {
                device: &config.device,
                work: config.work,
                handoff,
                work_access,
            })
            .ok()?;
            Some(Accepted::Session(
                reply,
                Session::new(dirs, peer, config.work, control, timing, &now, None),
            ))
        }
        Incoming::Pair {
            version: VERSION,
            device,
            work,
            code,
        } if valid_hex(&code, 32) => {
            let (config, key) = dirs.accept_pair(device, work, &code, now()).ok()?;
            let reply = encode(Outgoing::Paired {
                device: &config.device,
                work: config.work,
                key: &key,
            })
            .ok()?;
            Some(Accepted::Paired(reply))
        }
        Incoming::Autosync {
            version: VERSION,
            device,
            key,
            project,
        } => {
            let (_, peer) = authenticate(dirs, &device, &key)?;
            Some(Accepted::Autosync(dirs, peer, project))
        }
        Incoming::Sync {
            version: VERSION,
            device,
            key,
            project,
            snapshot,
            send,
        } => {
            let action = if send {
                sync::Action::Fetch(project)
            } else {
                sync::Action::Upload(project)
            };
            transfer(dirs, device, key, snapshot, action)
        }
        Incoming::Report {
            version: VERSION,
            device,
            key,
            snapshot,
            outcome,
        } => transfer(dirs, device, key, snapshot, sync::Action::Report(outcome)),
        Incoming::Chat {
            version: VERSION,
            device,
            key,
            snapshot,
            project,
            path,
            send,
        } => {
            let action = match (send, project, path) {
                (true, Some(project), Some(path)) => sync::Action::Install(project, path),
                (false, None, None) => sync::Action::Chat,
                _ => return None,
            };
            transfer(dirs, device, key, snapshot, action)
        }
        Incoming::Terminal {
            version: VERSION,
            device,
            key,
            stream,
        } => {
            let (config, peer) = authenticate(dirs, &device, &key)?;
            ((!config.work && !peer.work) || dirs.work_ready(&peer).ok()?)
                .then_some(Accepted::Terminal(dirs, peer, stream))
        }
        _ => None,
    });
    let handshake = Instant::now() + timing.handshake;
    match accepted {
        Some(Accepted::Session(reply, mut session)) => {
            stream.send(&reply, handshake, None)?;
            stream.watch_config(session.dirs.subscribe_unpair()?);
            session.exchange(&mut stream)
        }
        Some(Accepted::Paired(reply)) => Ok(stream.send(&reply, handshake, None)?),
        Some(Accepted::Transfer(request)) => sync::accept(request, stream, timing),
        Some(Accepted::Autosync(dirs, peer, key)) => auto::accept(dirs, &peer, &key, stream),
        Some(Accepted::Terminal(dirs, peer, id)) => {
            // This device's end may take longer to arrive than a handshake lasts.
            let found = stream::Pairing::new(dirs, &peer)
                .and_then(|pairing| Ok((stream::find(&pairing, &id, stream.input_fd())?, pairing)));
            let deadline = Instant::now() + timing.handshake;
            match found {
                Ok((local, pairing)) => {
                    stream.send(b"{\"type\":\"ready\"}\n", deadline, None)?;
                    let (input, output) = stream
                        .into_inner()
                        .context("the peer sent data before the terminal")?;
                    stream::pipe(local, &input, &output, &pairing)
                }
                Err(error) => {
                    let refusal = Outcome::of(Err(error)).line()?;
                    Ok(stream.send(&refusal, deadline, None)?)
                }
            }
        }
        None => {
            let _ = stream.send(b"{\"type\":\"refused\"}\n", handshake, None);
            bail!("link refused");
        }
    }
}

/// Exercise a candidate route before it replaces the one used by live windows.
pub(super) fn verify_ssh(
    dirs: &Dirs,
    prior: &Peer,
    route: &[String],
    require_work: bool,
) -> Result<()> {
    let config = dirs.config()?.context("link is not initialized")?;
    let peer = config
        .peers
        .iter()
        .find(|peer| peer.device == prior.device && secret_eq(&peer.key, &prior.key))
        .context("link peer changed")?;
    let mut candidate = peer.clone();
    candidate.work_trusted |= require_work;
    let (_child, mut stream) = DialChild::start(route)?;
    let (control, handoff) = greet(
        &config,
        &candidate,
        &mut stream,
        Instant::now() + Duration::from_secs(20),
        None,
    )?;
    ensure!(
        !require_work || control,
        "work access could not be verified on both profiles"
    );
    let confirmed = dirs.confirm_ssh_route(&config.device, peer, route, require_work)?;
    ownership::negotiated(dirs, &confirmed, handoff)
}

fn greet<R: Read + AsRawFd, W: Write + AsRawFd>(
    config: &Config,
    peer: &Peer,
    stream: &mut Stream<R, W>,
    deadline: Instant,
    stop: Option<&Stop>,
) -> Result<(bool, bool)> {
    let request = encode(Outgoing::Hello {
        version: VERSION,
        device: &config.device,
        key: &peer.key,
        handoff: peer.can_control(config.work),
        work_access: peer.work_trusted,
    })?;
    stream.send(&request, deadline, stop)?;
    let response = decode(stream.receive(deadline, stop)?);
    let Some(Incoming::Welcome {
        device,
        work,
        handoff,
        work_access,
    }) = response
    else {
        bail!("link refused")
    };
    ensure!(device == peer.device && work == peer.work, "link refused");
    let control = (!config.work && !peer.work) || (peer.work_trusted && work_access);
    Ok((control, handoff && control))
}

pub(super) fn dial(
    dirs: &Dirs,
    peer: &Peer,
    timing: Timing,
    now: &dyn Fn() -> SystemTime,
    stop: Option<&Stop>,
) -> bool {
    let mut seen_jobs = false;
    let _ = (|| -> Result<()> {
        let config = dirs.config()?.context("link is not initialized")?;
        ensure!(config.peers.contains(peer), "link peer changed");
        let (_child, mut stream) = DialChild::start(peer.command.as_deref().unwrap())?;
        let deadline = Instant::now() + timing.handshake;
        let (control, handoff) = greet(&config, peer, &mut stream, deadline, stop)?;
        ownership::negotiated(dirs, peer, handoff)?;
        let mut session = Session::new(dirs, peer.clone(), config.work, control, timing, now, stop);
        let result = session.exchange(&mut stream);
        seen_jobs = session.seen_jobs;
        result
    })();
    seen_jobs
}

struct Session<'a> {
    dirs: &'a Dirs,
    peer: Peer,
    work: bool,
    control: bool,
    timing: Timing,
    now: &'a dyn Fn() -> SystemTime,
    stop: Option<&'a Stop>,
    seen_jobs: bool,
    /// Running `crit link pull` processes for this peer's offers.
    pulls: Arc<AtomicUsize>,
    auto: auto::Scheduler,
}

impl<'a> Session<'a> {
    fn new(
        dirs: &'a Dirs,
        peer: Peer,
        work: bool,
        control: bool,
        timing: Timing,
        now: &'a dyn Fn() -> SystemTime,
        stop: Option<&'a Stop>,
    ) -> Self {
        Self {
            dirs,
            peer,
            work,
            control,
            timing,
            now,
            stop,
            seen_jobs: false,
            pulls: Arc::default(),
            auto: auto::Scheduler::default(),
        }
    }

    fn shares_projects(&self) -> bool {
        self.control
    }

    fn exchange<R: Read + AsRawFd, W: Write + AsRawFd>(
        &mut self,
        stream: &mut Stream<R, W>,
    ) -> Result<()> {
        let mut expiry = Instant::now() + self.timing.stale;
        let mut next_poll = Instant::now();
        let mut heartbeat = next_poll;
        // The status frame, then project and offer frames until each has been sent once.
        let mut sent = Vec::new();
        let mut status_len = 0;
        let mut sent_jobs = None;
        let mut offset = 0;
        // Both ends start a session knowing none of the other's projects.
        let mut projects = Vec::new();
        let mut projects_changed = false;
        let mut work_projects = None;
        if self.shares_projects() || self.peer.work_trusted {
            self.dirs.receive_projects(&self.peer, Vec::new())?;
        }
        let mut offers = self.dirs.watch_offers(&self.peer.device);
        let mut outbox = self.dirs.watch_outbox(&self.peer.device);
        let mut ownership = self.dirs.watch_ownership();
        let mut releases = Vec::new();
        let mut next_release = Instant::now();
        let mut next_sync = Instant::now();
        let mut offered: Vec<SnapshotId> = Vec::new();
        let mut pending = Vec::new();
        let mut config = self.dirs.watch_config();
        let mut activity = self.dirs.watch_activity();
        let mut publisher_present = false;
        let mut accepting = false;
        let cpus = self.shares_projects().then(super::Capacity::cpus);
        while !stopped(self.stop) && Instant::now() < expiry {
            if Instant::now() >= next_poll {
                let writable = offset == sent.len() && pending.is_empty();
                if config.changed()? {
                    let current = self.dirs.config()?.context("link is not initialized")?;
                    if !current.peers.contains(&self.peer) {
                        return Ok(());
                    }
                    if self.shares_projects() {
                        // An old offer, release or partly written frame may have been
                        // prepared before the checkout became work. Reconnect with an
                        // empty send buffer before advertising the new classification.
                        if work_projects
                            .as_ref()
                            .is_some_and(|old| old != &current.work_projects)
                        {
                            return Ok(());
                        }
                        let permitted: Vec<_> = current
                            .projects
                            .iter()
                            .filter(|p| current.can_share_project(&self.peer, &p.key))
                            .cloned()
                            .collect();
                        work_projects = Some(current.work_projects);
                        if projects != permitted {
                            projects = permitted;
                            projects_changed = true;
                        }
                    }
                }
                if offset == sent.len() {
                    let running = self.dirs.publisher_present()?;
                    let mut resend = Instant::now() >= heartbeat;
                    let ready =
                        running && self.shares_projects() && self.dirs.accepts_placement()?;
                    let presence_changed = running != publisher_present || ready != accepting;
                    accepting = ready;
                    if activity.changed()? || presence_changed || sent_jobs.is_none() {
                        publisher_present = running;
                        let jobs = self.dirs.outgoing(self.work, running)?;
                        if presence_changed || sent_jobs.as_ref() != Some(&jobs) {
                            sent =
                                jobs_frame(&jobs, cpus.map(|count| if ready { count } else { 0 }))?;
                            status_len = sent.len();
                            sent_jobs = Some(jobs);
                            resend = true;
                        }
                    }
                    sent.truncate(status_len);
                    if resend {
                        offset = 0;
                        heartbeat = Instant::now() + self.timing.heartbeat;
                    } else {
                        offset = status_len;
                    }
                    if projects_changed {
                        sent.extend_from_slice(&encode(Outgoing::Projects {
                            projects: &projects,
                        })?);
                        projects_changed = false;
                    }
                }
                next_poll = Instant::now() + self.timing.tick;
                if self.shares_projects() && offers.changed()? {
                    let policy = self.dirs.config()?.context("link is not initialized")?;
                    let mut current = self.dirs.offers(&self.peer.device)?;
                    current.retain(|(_, offer)| {
                        policy.can_share_project(&self.peer, &offer.project)
                            && self.peer.allows_job(
                                policy.work,
                                offer.work
                                    || policy.work_checkout(std::path::Path::new(&offer.checkout)),
                            )
                    });
                    offered.retain(|sent| current.iter().any(|(snapshot, _)| snapshot == sent));
                    for (snapshot, offer) in current {
                        if !offered.contains(&snapshot) {
                            pending.extend_from_slice(&encode(Outgoing::Offer {
                                project: &offer.project,
                                snapshot: &snapshot,
                                chat: offer.chat,
                            })?);
                            offered.push(snapshot);
                        }
                    }
                }
                if self.shares_projects() && writable {
                    if next_sync <= Instant::now() {
                        next_sync = Instant::now() + auto::INTERVAL;
                        if let Ok(keys) = auto::offer(self.dirs, &self.peer)
                            && !keys.is_empty()
                        {
                            pending.extend_from_slice(&encode(Outgoing::Autosyncs {
                                projects: &keys,
                                dial: self.peer.command.is_some(),
                            })?);
                        }
                    }
                    if ownership.changed()?
                        || (!releases.is_empty() && next_release <= Instant::now())
                    {
                        releases = ownership::releases(self.dirs, &self.peer)?;
                        next_release = Instant::now();
                    }
                    if !releases.is_empty() && next_release <= Instant::now() {
                        for grant in &releases {
                            pending.extend_from_slice(&encode(Outgoing::Release { grant })?);
                        }
                        next_release = Instant::now() + self.timing.heartbeat;
                    }
                }
                if self.shares_projects() && outbox.changed()? {
                    let policy = self.dirs.config()?.context("link is not initialized")?;
                    let now = (self.now)();
                    for note in self.dirs.take_outbox(&self.peer.device, now)? {
                        if let Note::Start(start) = &note
                            && (!policy.projects.iter().any(|p| p.key == start.project)
                                || !policy.can_share_project(&self.peer, &start.project))
                        {
                            let answer = Note::Result(Answer::new(
                                start.request.clone(),
                                false,
                                "The project is no longer shared with this device.",
                            ));
                            self.dirs.deliver(&self.peer.device, answer, now)?;
                            continue;
                        }
                        pending.extend_from_slice(&line(&note)?);
                    }
                }
                if offset == sent.len() && !pending.is_empty() {
                    sent.truncate(status_len);
                    offset = status_len;
                    sent.append(&mut pending);
                }
                if heartbeat > Instant::now() {
                    next_poll = next_poll.min(heartbeat);
                }
            }
            let mut remaining = &sent[offset..];
            let frame = stream.exchange(&mut remaining, next_poll.min(expiry), self.stop)?;
            offset = sent.len() - remaining.len();
            match frame {
                Frame::Line(_) => {
                    if self.dispatch(frame, &mut pending)? {
                        expiry = Instant::now() + self.timing.stale;
                        self.seen_jobs = true;
                    }
                }
                Frame::Closed => return Ok(()),
                Frame::Notified => next_poll = Instant::now(),
                Frame::Oversized | Frame::Timeout => (),
            }
        }
        Ok(())
    }

    /// All post-authentication message types are dispatched here.
    fn dispatch(&mut self, frame: Frame<'_>, pending: &mut Vec<u8>) -> Result<bool> {
        match decode(frame) {
            Some(Incoming::Jobs { jobs, cpus }) if jobs.len() <= MAX_JOBS => {
                let mut jobs: Vec<_> = jobs.into_iter().map(Summary::from).collect();
                if validate_jobs(&mut jobs, self.peer.work).is_ok() {
                    self.dirs.receive(
                        &self.peer,
                        jobs,
                        cpus.filter(|_| self.shares_projects()),
                        (self.now)(),
                    )
                } else {
                    Ok(false)
                }
            }
            Some(Incoming::Autosyncs { projects, dial }) if self.shares_projects() => {
                self.auto.start(self.dirs, &self.peer, projects, dial);
                Ok(false)
            }
            Some(Incoming::Projects { projects }) if self.shares_projects() => {
                let projects: Vec<_> = projects.into_iter().map(Project::from).collect();
                if projects::validate(&projects).is_ok() {
                    self.dirs.receive_projects(&self.peer, projects)?;
                }
                Ok(false)
            }
            // Only the peer that paired with a command can open the transfer.
            Some(Incoming::Offer {
                project,
                snapshot,
                chat,
            }) if self.shares_projects() && self.peer.command.is_some() => {
                sync::spawn_pull(&self.peer.device, &project, &snapshot, chat, &self.pulls);
                Ok(false)
            }
            Some(Incoming::Release { grant }) if self.shares_projects() => {
                if let Some(installed) = ownership::receive_release(self.dirs, &self.peer, &grant)?
                {
                    pending.extend_from_slice(&encode(Outgoing::Receipt {
                        job: &grant.job,
                        request: &grant.request,
                        installed,
                    })?);
                }
                Ok(false)
            }
            Some(Incoming::Receipt {
                job,
                request,
                installed,
            }) if self.shares_projects() => {
                ownership::receive_receipt(
                    self.dirs,
                    &self.peer,
                    &job,
                    &request,
                    installed,
                    (self.now)(),
                )?;
                Ok(false)
            }
            Some(Incoming::Start(start)) if self.shares_projects() => {
                self.receive_note(Note::Start(start))
            }
            Some(Incoming::Move(moved)) if self.shares_projects() => {
                self.receive_note(Note::Move(moved))
            }
            Some(Incoming::View(view)) if self.shares_projects() => {
                self.receive_note(Note::View(view))
            }
            Some(Incoming::Close(close)) if self.shares_projects() => {
                self.receive_note(Note::Close(close))
            }
            Some(Incoming::Result(answer)) if self.shares_projects() => {
                self.receive_note(Note::Result(answer))
            }
            _ => Ok(false),
        }
    }

    /// Keeps a peer's note for this profile's window. A request that no window will see is
    /// answered here, so that the peer does not wait for it.
    fn receive_note(&self, note: Note) -> Result<bool> {
        if !note.valid() {
            return Ok(false);
        }
        let now = (self.now)();
        let request = match &note {
            Note::Result(_) => None,
            _ => Some(note.request().clone()),
        };
        let refusal = if matches!(&note, Note::Start(start) if start.resume.is_some()) {
            "update both devices to safely move a chat"
        } else if request.is_some() && !self.dirs.publisher_present()? {
            "Crit is not open there"
        } else if self.dirs.deliver(&self.peer.device, note, now)? {
            return Ok(false);
        } else {
            "too many requests are waiting there"
        };
        if let Some(request) = request {
            let answer = Note::Result(Answer::new(request, false, refusal));
            self.dirs.post(&self.peer.device, answer, now)?;
        }
        Ok(false)
    }
}
