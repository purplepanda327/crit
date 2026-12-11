//! A staged checkpoint is a copy. Only a durable release by its current owner allows it
//! to start. Status connections repeat outstanding releases, including after either restarts.

use super::{
    DeviceId, JobId, Landed, RequestId, Requests, SnapshotId,
    projects::ProjectKey,
    protocol::Timing,
    requests::{Answer, Note},
    store::{Config, Dirs, Peer, flock, open_lock, read_json, try_lock, write_json},
    sync,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[cfg(test)]
mod tests;

const ENVELOPE: &str = "crit-handoff.json";
// Pending releases can stay offline indefinitely. Bound admission instead of evicting a
// checkpoint that the source already trusts. Four maximum-size wire packages fit here.
const MAX_STAGED_BYTES: u64 = 4 * (601 << 20);

// One most recent release per former source. Even the maximum proof fits a status frame.
const MAX_PRIOR_RELEASES: usize = 256;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PriorRelease {
    source: DeviceId,
    target: DeviceId,
    generation: u64,
    request: RequestId,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    work: bool,
}

impl PriorRelease {
    fn matches(&self, grant: &Grant) -> bool {
        self.generation == grant.generation
            && self.request == grant.request
            && self.source == grant.source
            && self.target == grant.target
            && self.work == grant.work
    }
}

/// The same identity, predecessor and destination travel inside the checkpoint and the release.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub job: JobId,
    pub request: RequestId,
    pub checkpoint: SnapshotId,
    source: DeviceId,
    target: DeviceId,
    generation: u64,
    previous: Option<RequestId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prior: Vec<PriorRelease>,
    program: String,
    /// Once a work profile, checkout or owner classifies a job, later owners keep the mark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    interrupted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

impl Grant {
    fn onward_proof(&self) -> Vec<PriorRelease> {
        let mut prior = self.prior.clone();
        prior.retain(|proof| proof.source != self.source);
        if prior.len() == MAX_PRIOR_RELEASES {
            prior.remove(0);
        }
        prior.push(PriorRelease {
            source: self.source.clone(),
            target: self.target.clone(),
            generation: self.generation,
            request: self.request.clone(),
            work: self.work,
        });
        prior
    }

    /// Starting with our own unpredictable release ID, follow the latest relinquishment
    /// of each successive holder through to this grant's immediate predecessor.
    fn follows_release(&self, released: &Grant) -> bool {
        let Some(mut proof) = self.prior.iter().find(|proof| proof.matches(released)) else {
            return false;
        };
        while proof.generation.checked_add(1) != Some(self.generation) {
            let Some(next) = self
                .prior
                .iter()
                .find(|next| next.source == proof.target && next.generation > proof.generation)
            else {
                return false;
            };
            proof = next;
        }
        proof.target == self.source && Some(&proof.request) == self.previous.as_ref()
    }

    fn valid_proof(&self) -> bool {
        if self.generation == 0
            || self.source == self.target
            || (self.generation == 1) != self.previous.is_none()
            || self.prior.len() > MAX_PRIOR_RELEASES
        {
            return false;
        }
        // Older direct grants contain only "previous". They still require an exact match
        // when returning and can never prove a skipped ownership generation.
        let Some(last) = self.prior.last() else {
            return true;
        };
        if last.generation.checked_add(1) != Some(self.generation)
            || last.target != self.source
            || Some(&last.request) != self.previous.as_ref()
        {
            return false;
        }
        let mut sources = std::collections::BTreeSet::new();
        self.prior.iter().all(|proof| {
            proof.generation > 0
                && proof.source != proof.target
                && (!proof.work || self.work)
                && sources.insert(&proof.source)
        }) && self.prior.windows(2).all(|pair| {
            pair[0].generation < pair[1].generation
                && (!pair[0].work || pair[1].work)
                && (pair[0].generation + 1 != pair[1].generation
                    || pair[0].target == pair[1].source)
        })
    }
}

pub(super) struct Moving<'a> {
    pub job: &'a JobId,
    pub interrupted: bool,
    pub label: Option<&'a str>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Phase {
    /// The source is fenced before a release is exposed to the transport.
    Released,
    /// The receiver owns this generation and can open the staged checkpoint offline.
    Pending,
    /// The receiver has saved the new pane's stable job ID.
    Installed,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    grant: Grant,
    phase: Phase,
    /// The peer's pairing when this generation arrived or left.
    pairing: String,
    #[serde(default)]
    confirmed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    continuation_taken: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Staged {
    grant: Grant,
    pairing: String,
    project: ProjectKey,
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opened: Option<PathBuf>,
    commit: String,
    digest: String,
    /// Written only after installing the package, before a window can start the agent.
    resume: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Sent {
    grant: Grant,
    pairing: String,
}

/// A checkpoint installed for this receiving device's agent and checkout.
#[derive(Debug)]
pub struct Handoff {
    pub request: RequestId,
    pub device: DeviceId,
    pub job: JobId,
    pub checkout: PathBuf,
    pub path: PathBuf,
    pub program: String,
    pub resume: String,
    pub work: bool,
    pub interrupted: bool,
    pub label: Option<String>,
}

/// Held by one local window until its workspace checkpoint includes the new pane.
#[derive(Debug)]
pub struct HandoffClaim {
    pub handoff: Handoff,
    _lock: File,
}

fn pairing(peer: &Peer) -> String {
    format!("{:x}", Sha256::digest(peer.key.as_bytes()))
}

fn control_peer<'a>(dirs: &Dirs, config: &'a Config, device: &DeviceId) -> Result<&'a Peer> {
    let peer = config
        .peers
        .iter()
        .find(|peer| peer.device == *device && peer.can_control(config.work))
        .context("the pairing is not authorized to move chats")?;
    check_work_capability(dirs, config, peer)?;
    Ok(peer)
}

fn allows_grant(config: &Config, peer: &Peer, grant: &Grant, project: Option<&ProjectKey>) -> bool {
    let work_origin = config.work
        || peer.work
        || config.peers.iter().filter(|known| known.work).any(|known| {
            grant
                .prior
                .iter()
                .any(|release| known.device == release.source || known.device == release.target)
        });
    peer.allows_job(config.work, grant.work)
        && (!work_origin || grant.work)
        && project.is_none_or(|key| {
            config.can_share_project(peer, key) && (grant.work || !config.project_is_work(key))
        })
}

fn configured(dirs: &Dirs) -> Result<Config> {
    dirs.config()?.context("link is not initialized")
}

fn record_path(dirs: &Dirs, job: &JobId) -> PathBuf {
    dirs.root.join("ownership").join(format!("{job}.json"))
}

/// A freshly created profile or peer subdirectory must also survive a machine crash.
fn sync_directories(dirs: &Dirs, directory: &Path) -> Result<()> {
    // root is STATE/link/PROFILE. STATE itself already belongs to the application.
    let state = dirs
        .root
        .parent()
        .and_then(Path::parent)
        .context("invalid link state directory")?;
    for ancestor in directory.ancestors() {
        File::open(ancestor)?.sync_all()?;
        if ancestor == state {
            break;
        }
    }
    Ok(())
}

fn save_record(dirs: &Dirs, record: &Record) -> Result<()> {
    let path = record_path(dirs, &record.grant.job);
    write_json(&path, record, true)?;
    sync_directories(dirs, path.parent().unwrap())
}

fn staging_path(dirs: &Dirs, device: &DeviceId, checkpoint: &SnapshotId) -> PathBuf {
    dirs.root
        .join("checkpoints")
        .join(device.to_string())
        .join(format!("{checkpoint}.json"))
}

fn sent_path(dirs: &Dirs, checkpoint: &SnapshotId) -> PathBuf {
    dirs.root
        .join("sent-checkpoints")
        .join(format!("{checkpoint}.json"))
}

fn sent_project(dirs: &Dirs, checkpoint: &SnapshotId) -> Result<Option<ProjectKey>> {
    read_json(&sent_path(dirs, checkpoint).with_extension("project"))
}

fn records(dirs: &Dirs) -> Result<Vec<Record>> {
    let entries = match fs::read_dir(dirs.root.join("ownership")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut records = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && let Some(record) = read_json(&path)?
        {
            records.push(record);
        }
    }
    Ok(records)
}

/// An old workspace can still contain a released pane if the source died before its next save.
pub(super) fn reconcile_local(dirs: &Dirs, jobs: &mut Vec<super::Summary>) -> Result<()> {
    let owned = records(dirs)?;
    jobs.retain_mut(|job| {
        let Some(record) = owned.iter().find(|record| record.grant.job == job.id) else {
            return true;
        };
        job.work |= record.grant.work;
        record.phase == Phase::Installed
    });
    Ok(())
}

pub(super) fn reconcile_peers(dirs: &Dirs, peers: &mut [super::PeerView]) -> Result<()> {
    let records = records(dirs)?;
    if records.is_empty() {
        return Ok(());
    }
    let config = configured(dirs)?;
    let native_work = dirs.work_job_ids()?;
    for record in records {
        let grant = &record.grant;
        let work = grant.work
            || config.work
            || native_work.contains(&grant.job)
            || (record.phase == Phase::Released
                && !config.work_projects.is_empty()
                && sent_project(dirs, &grant.checkpoint)?
                    .is_some_and(|project| config.project_is_work(&project)));
        let eligible = |peer: &super::PeerView| {
            super::allows_job(config.work, peer.work, peer.work_trusted, work)
        };
        // A confirmed recipient may have released the chat onward. Prefer a live row to
        // an offline/stopped cache, using the last directly known owner to break a tie.
        let owner = if record.phase == Phase::Released && record.confirmed {
            peers
                .iter()
                .filter(|peer| eligible(peer))
                .filter_map(|peer| {
                    let job = peer.jobs.iter().find(|job| job.id == grant.job)?;
                    Some((
                        (
                            !peer.reachable,
                            job.state == super::JobState::Stopped,
                            peer.device != grant.target,
                            &peer.device,
                        ),
                        &peer.device,
                    ))
                })
                .min_by_key(|(rank, _)| *rank)
                .map(|(_, device)| device.clone())
        } else {
            Some(grant.target.clone())
        };
        for peer in peers.iter_mut() {
            if !eligible(peer) {
                if let Some(row) = peer.jobs.iter_mut().find(|row| row.id == grant.job) {
                    row.work |= work;
                    if row.work {
                        row.description = None;
                    }
                }
                continue;
            }
            if record.phase != Phase::Released || owner.as_ref() != Some(&peer.device) {
                peer.jobs.retain(|job| job.id != grant.job);
            } else if let Some(row) = peer.jobs.iter_mut().find(|row| row.id == grant.job) {
                row.work |= work;
                if !record.confirmed {
                    row.state = super::JobState::Waiting;
                }
            } else if !record.confirmed {
                peer.jobs.push(super::Summary {
                    id: grant.job.clone(),
                    state: super::JobState::Waiting,
                    work,
                    description: Some(grant.label.clone().unwrap_or_else(|| grant.program.clone())),
                });
                peer.jobs.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            }
        }
    }
    Ok(())
}

pub(super) fn capability_path(dirs: &Dirs, peer: &Peer) -> PathBuf {
    dirs.root
        .join("handoff-peers")
        .join(peer.device.to_string())
}

/// Only the authenticated Hello/Welcome negotiation sets this cache. Old peers never grant.
pub(super) fn negotiated(dirs: &Dirs, peer: &Peer, capable: bool) -> Result<()> {
    let _lock = dirs.config_lock()?;
    if !configured(dirs)?.peers.contains(peer) {
        return Ok(());
    }
    let path = capability_path(dirs, peer);
    if capable {
        let key = pairing(peer);
        if read_json::<String>(&path)?.as_ref() != Some(&key) {
            write_json(&path, &key, false)?;
        }
    } else if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error.into());
    }
    Ok(())
}

fn local_record(dirs: &Dirs, job: &JobId) -> Result<Option<Record>> {
    let record: Option<Record> = read_json(&record_path(dirs, job))?;
    ensure!(
        record
            .as_ref()
            .is_none_or(|record| record.grant.job == *job),
        "invalid job ownership"
    );
    Ok(record)
}

pub(super) fn is_work_job(dirs: &Dirs, job: &JobId) -> Result<bool> {
    Ok(
        local_record(dirs, job)?.is_some_and(|record| record.grant.work)
            || dirs.work_job_ids()?.contains(job),
    )
}

fn next_generation(record: Option<&Record>) -> Result<(u64, Option<RequestId>)> {
    let Some(record) = record else {
        return Ok((1, None));
    };
    ensure!(
        record.phase == Phase::Installed,
        "the chat is waiting for its owner"
    );
    let next = record
        .grant
        .generation
        .checked_add(1)
        .context("the handoff generation is exhausted")?;
    Ok((next, Some(record.grant.request.clone())))
}

fn can_receive(dirs: &Dirs, grant: &Grant) -> Result<bool> {
    if !grant.valid_proof() || (!grant.work && dirs.work_job_ids()?.contains(&grant.job)) {
        return Ok(false);
    }
    let Some(record) = local_record(dirs, &grant.job)? else {
        // The sender may already have hosted this chat after an earlier move.
        // An incoming ID cannot claim a pre-link or unrelated local pane with that ID.
        return Ok((grant.generation == 1 || !grant.prior.is_empty())
            && !dirs
                .outgoing(configured(dirs)?.work, true)?
                .iter()
                .any(|job| job.id == grant.job));
    };
    if record.grant.work && !grant.work {
        return Ok(false);
    }
    if record.grant == *grant {
        return Ok(record.phase != Phase::Released);
    }
    if record.phase != Phase::Released || grant.generation <= record.grant.generation {
        return Ok(false);
    }
    if record.grant.generation.checked_add(1) == Some(grant.generation) {
        return Ok(record.grant.target == grant.source
            && Some(&record.grant.request) == grant.previous.as_ref());
    }
    Ok(grant.follows_release(&record.grant))
}

pub(super) fn prepare(
    dirs: &Dirs,
    config: &Config,
    peer: &Peer,
    moving: Moving<'_>,
    project: &ProjectKey,
    checkpoint: &SnapshotId,
    program: &str,
) -> Result<Grant> {
    let Moving {
        job,
        interrupted,
        label,
    } = moving;
    if let Some(label) = label {
        super::store::label_valid(label)?;
    }
    let _lock = dirs.config_lock()?;
    let current = configured(dirs)?;
    ensure!(
        current.device == config.device && control_peer(dirs, &current, &peer.device)? == peer,
        "the pairing changed"
    );
    ensure!(
        current.can_share_project(peer, project),
        "this project cannot be shared with that device"
    );
    check_capability(dirs, peer)?;
    let old = local_record(dirs, job)?;
    let work = job_work(dirs, &current, peer, job, Some(project), old.as_ref())?;
    let (generation, previous) = next_generation(old.as_ref())?;
    let prior = old
        .as_ref()
        .map(|record| record.grant.onward_proof())
        .unwrap_or_default();
    Ok(Grant {
        job: job.clone(),
        request: RequestId::random()?,
        checkpoint: checkpoint.clone(),
        source: current.device,
        target: peer.device.clone(),
        generation,
        previous,
        prior,
        program: program.to_owned(),
        work,
        interrupted,
        label: label.map(str::to_owned),
    })
}

pub(super) fn has_capability(dirs: &Dirs, peer: &Peer) -> Result<bool> {
    Ok(read_json::<String>(&capability_path(dirs, peer))? == Some(pairing(peer)))
}

pub(super) fn check_work_capability(dirs: &Dirs, config: &Config, peer: &Peer) -> Result<()> {
    ensure!(
        !(config.work || peer.work) || dirs.work_ready(peer)?,
        "both devices must authorize this work pairing"
    );
    Ok(())
}

fn check_capability(dirs: &Dirs, peer: &Peer) -> Result<()> {
    ensure!(
        has_capability(dirs, peer)?,
        "both devices must run a Crit version that can safely hand off a chat"
    );
    Ok(())
}

fn job_work(
    dirs: &Dirs,
    config: &Config,
    peer: &Peer,
    job: &JobId,
    project: Option<&ProjectKey>,
    old: Option<&Record>,
) -> Result<bool> {
    let work = config.work
        || peer.work
        || project.is_some_and(|key| config.project_is_work(key))
        || old.is_some_and(|record| record.grant.work)
        || dirs.work_job_ids()?.contains(job)
        || dirs
            .outgoing(config.work, true)?
            .iter()
            .any(|row| row.id == *job && row.work);
    ensure!(
        peer.allows_job(config.work, work),
        "this device cannot receive work chats"
    );
    Ok(work)
}

fn digest(files: &[(String, Vec<u8>)]) -> String {
    let mut hash = Sha256::new();
    for (name, data) in files {
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name.as_bytes());
        hash.update((data.len() as u64).to_be_bytes());
        hash.update(data);
    }
    format!("{:x}", hash.finalize())
}

/// Only whole packages with a binding can still be acknowledged. A later committed
/// generation irrevocably supersedes competing stages for that same chat.
fn staged_bytes(dirs: &Dirs) -> Result<u64> {
    let mut total = 0u64;
    for peer in fs::read_dir(dirs.root.join("checkpoints"))? {
        let peer = peer?;
        if !peer.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(peer.path())? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "chat") {
                continue;
            }
            let Some(staged): Option<Staged> = read_json(&path.with_extension("json"))? else {
                fs::remove_file(path)?;
                continue;
            };
            let retired = local_record(dirs, &staged.grant.job)?.is_some_and(|record| {
                record.grant.generation >= staged.grant.generation
                    && (record.grant != staged.grant || record.phase == Phase::Installed)
            });
            if retired {
                discard_package(dirs, &staged.grant)?;
            } else {
                total = total.saturating_add(fs::metadata(path)?.len());
            }
        }
    }
    Ok(total)
}

fn discard_package(dirs: &Dirs, grant: &Grant) -> Result<()> {
    let metadata = staging_path(dirs, &grant.source, &grant.checkpoint);
    let path = metadata.with_extension("chat");
    if !path.try_exists()? {
        return Ok(());
    }
    if let Some(staged) = read_json::<Staged>(&metadata)? {
        let config = configured(dirs)?;
        if let Some(project) = config
            .projects
            .iter()
            .find(|linked| linked.key == staged.project)
        {
            sync::retire(Path::new(&project.path), &grant.checkpoint, &staged.commit)?;
        }
    }
    match fs::remove_file(&path) {
        Ok(()) => File::open(path.parent().unwrap())?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(super) fn seal(files: &mut Vec<(String, Vec<u8>)>, grant: &Grant) -> Result<()> {
    files.push((ENVELOPE.to_owned(), serde_json::to_vec(grant)?));
    Ok(())
}

/// Acknowledges bytes only after publishing the complete private package and its binding.
pub(super) fn stage(
    dirs: &Dirs,
    peer: &Peer,
    checkpoint: &SnapshotId,
    project: &ProjectKey,
    path: &Path,
    mut files: Vec<(String, Vec<u8>)>,
) -> Result<()> {
    let index = files
        .iter()
        .position(|(name, _)| name == ENVELOPE)
        .context("update both devices to safely move a chat")?;
    let envelope = files.swap_remove(index).1;
    ensure!(
        envelope.len() <= super::transport::MAX_LINE,
        "invalid chat handoff"
    );
    let grant: Grant = serde_json::from_slice(&envelope).context("invalid chat handoff")?;
    ensure!(grant.valid_proof(), "invalid handoff history");
    if let Some(label) = &grant.label {
        super::store::label_valid(label)?;
    }
    let config = configured(dirs)?;
    ensure!(
        control_peer(dirs, &config, &peer.device)? == peer
            && grant.source == peer.device
            && grant.target == config.device
            && grant.checkpoint == *checkpoint
            && allows_grant(&config, peer, &grant, Some(project)),
        "invalid checkpoint destination"
    );
    let commit = sync::verify_landing(dirs, peer, checkpoint, project, path)?;
    crate::chat_transfer::validate_checkpoint(&files, &grant.program)?;
    let digest = digest(&files);
    let metadata = staging_path(dirs, &peer.device, checkpoint);
    let directory = metadata.parent().unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let mut package = tempfile::NamedTempFile::new_in(directory)?;
    sync::write_chat(&files, &mut package)?;
    package.as_file().sync_all()?;

    let _lock = dirs.config_lock()?;
    let config = configured(dirs)?;
    ensure!(
        control_peer(dirs, &config, &peer.device)? == peer
            && allows_grant(&config, peer, &grant, Some(project)),
        "the pairing or project authorization changed"
    );
    ensure!(
        config.projects.iter().any(|linked| linked.key == *project),
        sync::NOT_LINKED
    );
    let key = pairing(peer);
    if let Some(old) = read_json::<Staged>(&metadata)? {
        ensure!(
            old.pairing == key
                && old.grant == grant
                && old.project == *project
                && old.path == path
                && old.digest == digest
                && old.commit == commit,
            "conflicting chat checkpoint"
        );
        return Ok(());
    }
    ensure!(
        can_receive(dirs, &grant)?,
        "this device already has a newer owner for that chat"
    );
    ensure!(
        staged_bytes(dirs)?.saturating_add(package.as_file().metadata()?.len()) <= MAX_STAGED_BYTES,
        "this device is full of pending chat checkpoints; finish a pending handoff first"
    );
    sync::preserve(path, checkpoint, &commit)?;
    package.persist(metadata.with_extension("chat"))?;
    let staged = Staged {
        grant,
        pairing: key,
        project: project.clone(),
        path: path.to_owned(),
        opened: None,
        commit,
        digest,
        resume: None,
    };
    write_json(&metadata, &staged, true)?;
    sync_directories(dirs, directory)
}

/// The sender's proof that this particular recipient durably staged these bytes.
pub(super) fn acknowledged(
    dirs: &Dirs,
    peer: &Peer,
    grant: &Grant,
    project: &ProjectKey,
) -> Result<()> {
    let _lock = dirs.config_lock()?;
    let config = configured(dirs)?;
    ensure!(
        control_peer(dirs, &config, &peer.device)? == peer
            && grant.source == config.device
            && grant.target == peer.device
            && allows_grant(&config, peer, grant, Some(project)),
        "the pairing or project authorization changed"
    );
    // Personal grants retain their old format for an already-running sender. Save the
    // project first so a new sender can recheck it before exposing the acknowledgment.
    let path = sent_path(dirs, &grant.checkpoint);
    write_json(&path.with_extension("project"), project, true)?;
    write_json(
        &path,
        &Sent {
            grant: grant.clone(),
            pairing: pairing(peer),
        },
        true,
    )
}

pub(super) fn releases(dirs: &Dirs, peer: &Peer) -> Result<Vec<Grant>> {
    let directory = dirs.root.join("ownership");
    if !directory.try_exists()? {
        return Ok(Vec::new());
    }
    let _lock = dirs.config_lock()?;
    let config = configured(dirs)?;
    if control_peer(dirs, &config, &peer.device).ok() != Some(peer) {
        return Ok(Vec::new());
    }
    let key = pairing(peer);
    let native_work = dirs.work_job_ids()?;
    let mut grants = Vec::new();
    for record in records(dirs)? {
        if record.phase != Phase::Released
            || record.confirmed
            || record.grant.target != peer.device
            || record.pairing != key
            || (!record.grant.work && native_work.contains(&record.grant.job))
        {
            continue;
        }
        let project = sent_project(dirs, &record.grant.checkpoint)?;
        if allows_grant(&config, peer, &record.grant, project.as_ref()) {
            grants.push(record.grant);
        }
    }
    if !grants.is_empty() {
        // The releasing process could have died between rename and fsync. No independent
        // status server can export the grant before its source fence is durable.
        sync_directories(dirs, &directory)?;
    }
    Ok(grants)
}

/// Receipt is safe to repeat. A later generation never reopens an earlier one.
pub(super) fn receive_release(dirs: &Dirs, peer: &Peer, grant: &Grant) -> Result<Option<bool>> {
    let _lock = dirs.config_lock()?;
    let config = configured(dirs)?;
    if control_peer(dirs, &config, &peer.device).ok() != Some(peer)
        || grant.source != peer.device
        || grant.target != config.device
        || !allows_grant(&config, peer, grant, None)
    {
        return Ok(None);
    }
    let key = pairing(peer);
    let old = local_record(dirs, &grant.job)?;
    let Some(staged): Option<Staged> =
        read_json(&staging_path(dirs, &peer.device, &grant.checkpoint))?
    else {
        return Ok(None);
    };
    if staged.grant != *grant
        || staged.pairing != key
        || !allows_grant(&config, peer, grant, Some(&staged.project))
    {
        return Ok(None);
    }
    if let Some(record) = &old
        && record.grant == *grant
    {
        if record.phase == Phase::Installed && record.pairing == key {
            discard_package(dirs, grant)?;
        }
        return Ok((record.phase != Phase::Released && record.pairing == key)
            .then_some(record.phase == Phase::Installed));
    }
    // Its installed acknowledgment may have been lost just before we released onward.
    // A replay can recover that receipt without reclaiming or reopening the old chat.
    if old
        .as_ref()
        .is_some_and(|record| record.grant.prior.iter().any(|prior| prior.matches(grant)))
    {
        return Ok(Some(true));
    }
    if !can_receive(dirs, grant)? {
        return Ok(None);
    }
    let record = Record {
        grant: grant.clone(),
        phase: Phase::Pending,
        pairing: key,
        confirmed: false,
        continuation_taken: false,
    };
    save_record(dirs, &record)?;
    // Reclaim losing stages even when this is the last move this device ever receives.
    // A cleanup failure cannot undo the ownership already saved above.
    let _ = staged_bytes(dirs);
    Ok(Some(false))
}

pub(super) fn receive_receipt(
    dirs: &Dirs,
    peer: &Peer,
    job: &JobId,
    request: &RequestId,
    installed: bool,
    now: SystemTime,
) -> Result<()> {
    if !installed {
        return Ok(());
    }
    let _lock = dirs.config_lock()?;
    let config = configured(dirs)?;
    let Some(mut record) = local_record(dirs, job)? else {
        return Ok(());
    };
    if control_peer(dirs, &config, &peer.device).ok() == Some(peer)
        && allows_grant(&config, peer, &record.grant, None)
        && record.phase == Phase::Released
        && !record.confirmed
        && record.grant.request == *request
        && record.grant.target == peer.device
        && record.pairing == pairing(peer)
    {
        let reply = Note::Result(Answer::new(request.clone(), true, &job.to_string()));
        if dirs.deliver(&peer.device, reply, now)? {
            record.confirmed = true;
            save_record(dirs, &record)?;
        }
    }
    Ok(())
}

impl Requests {
    /// Check while the source pane is still open. A version-1 peer without grants can still
    /// view personal jobs and send checkouts.
    pub fn can_handoff(&self, job: &JobId, device: &DeviceId) -> Result<()> {
        let config = configured(&self.dirs)?;
        let peer = control_peer(&self.dirs, &config, device)?;
        check_capability(&self.dirs, peer)?;
        let old = local_record(&self.dirs, job)?;
        job_work(&self.dirs, &config, peer, job, None, old.as_ref())?;
        ensure!(
            self.dirs
                .view(&config, SystemTime::now(), Timing::DEFAULT.stale)?
                .iter()
                .any(|peer| peer.device == *device && peer.reachable),
            "the receiving device is offline"
        );
        next_generation(old.as_ref())?;
        Ok(())
    }

    /// Commit only after the source agent is stopped and the host has acknowledged the snapshot.
    /// All remaining delivery and startup are recoverable from disk.
    pub fn release(
        &self,
        job: &JobId,
        device: &DeviceId,
        landed: &Landed,
        program: &str,
    ) -> Result<RequestId> {
        let checkpoint = landed
            .checkpoint
            .as_ref()
            .context("the receiving device did not acknowledge a safe checkpoint")?;
        let _lock = self.dirs.config_lock()?;
        let config = configured(&self.dirs)?;
        let peer = control_peer(&self.dirs, &config, device)?;
        let sent: Sent = read_json(&sent_path(&self.dirs, checkpoint))?
            .context("missing checkpoint acknowledgment")?;
        let project = sent_project(&self.dirs, checkpoint)?;
        let grant = sent.grant;
        ensure!(
            sent.pairing == pairing(peer)
                && grant.source == config.device
                && grant.target == *device
                && grant.job == *job
                && grant.checkpoint == *checkpoint
                && grant.program == program
                && allows_grant(&config, peer, &grant, project.as_ref()),
            "the checkpoint belongs to another job or device"
        );
        let old = local_record(&self.dirs, job)?;
        if old
            .as_ref()
            .is_some_and(|record| record.phase == Phase::Released && record.grant == grant)
        {
            sync_directories(&self.dirs, record_path(&self.dirs, job).parent().unwrap())?;
            return Ok(grant.request);
        }
        let (generation, previous) = next_generation(old.as_ref())?;
        let work = job_work(
            &self.dirs,
            &config,
            peer,
            job,
            project.as_ref(),
            old.as_ref(),
        )?;
        ensure!(
            grant.generation == generation && grant.previous == previous && (!work || grant.work),
            "the checkpoint is from an older owner"
        );
        let request = grant.request.clone();
        save_record(
            &self.dirs,
            &Record {
                grant,
                phase: Phase::Released,
                pairing: sent.pairing,
                confirmed: false,
                continuation_taken: false,
            },
        )?;
        Ok(request)
    }

    /// Old workspace snapshots cannot restart released chats. A pending grant goes through
    /// claim(), which validates the exact installed checkpoint even after an offline restart.
    pub fn can_restore(&self, job: &JobId) -> Result<bool> {
        Ok(local_record(&self.dirs, job)?.is_none_or(|record| record.phase == Phase::Installed))
    }

    pub fn pending_handoffs(&self) -> Result<Vec<JobId>> {
        Ok(records(&self.dirs)?
            .into_iter()
            .filter(|record| record.phase == Phase::Pending)
            .map(|record| record.grant.job)
            .collect())
    }

    pub fn claim(&self, job: &JobId) -> Result<Option<HandoffClaim>> {
        let lock = open_lock(&self.dirs.root.join("claims").join(job.to_string()))?;
        if !try_lock(&lock, libc::LOCK_EX)? {
            return Ok(None);
        }
        let Some(record) = local_record(&self.dirs, job)? else {
            return Ok(None);
        };
        if record.phase != Phase::Pending {
            return Ok(None);
        }
        let grant = &record.grant;
        let config = configured(&self.dirs)?;
        ensure!(
            config.device == grant.target && (grant.work || !config.work),
            "the checkpoint belongs to a different profile"
        );
        let metadata = staging_path(&self.dirs, &grant.source, &grant.checkpoint);
        let mut staged: Staged =
            read_json(&metadata)?.context("the acknowledged checkpoint is missing")?;
        ensure!(
            staged.grant == *grant && staged.pairing == record.pairing,
            "the checkpoint does not match its owner"
        );
        if grant.work || config.project_is_work(&staged.project) {
            let source = control_peer(&self.dirs, &config, &grant.source)?;
            ensure!(
                pairing(source) == record.pairing
                    && allows_grant(&config, source, grant, Some(&staged.project)),
                "this profile is not authorized to install this work checkpoint"
            );
        }
        let project = config
            .projects
            .iter()
            .find(|linked| linked.key == staged.project)
            .context(sync::NOT_LINKED)?;
        let resume = match &staged.resume {
            Some(resume) => resume.clone(),
            None => {
                let path = sync::checkpoint_checkout(
                    &self.dirs,
                    &project.key,
                    Path::new(&project.path),
                    &staged.path,
                    &grant.checkpoint,
                    &staged.commit,
                )?;
                let mut input = io::BufReader::new(File::open(metadata.with_extension("chat"))?);
                let files = sync::read_chat(&mut input)?;
                ensure!(
                    digest(&files) == staged.digest,
                    "the staged checkpoint is damaged"
                );
                crate::chat_transfer::validate_checkpoint(&files, &grant.program)?;
                let resume = crate::chat_transfer::unpack(&files, &path)?;
                staged.opened = (path != staged.path).then_some(path);
                staged.resume = Some(resume.clone());
                write_json(&metadata, &staged, true)?;
                resume
            }
        };
        Ok(Some(HandoffClaim {
            handoff: Handoff {
                request: grant.request.clone(),
                device: grant.source.clone(),
                job: job.clone(),
                checkout: PathBuf::from(&project.path),
                path: staged.opened.unwrap_or(staged.path),
                program: grant.program.clone(),
                resume,
                work: grant.work,
                interrupted: grant.interrupted,
                label: grant.label.clone(),
            },
            _lock: lock,
        }))
    }

    /// Consume a planned shutdown's continuation before starting its native agent.
    /// A crashed or retried opener can reopen the chat but cannot submit this turn again.
    pub fn take_continuation(&self, claim: &HandoffClaim) -> Result<bool> {
        if !claim.handoff.interrupted {
            return Ok(false);
        }
        let _lock = self.dirs.config_lock()?;
        let job = &claim.handoff.job;
        let mut record = local_record(&self.dirs, job)?.context("the job has no local grant")?;
        ensure!(
            record.phase == Phase::Pending && record.grant.request == claim.handoff.request,
            "the job has a different owner"
        );
        if !record.grant.interrupted || record.continuation_taken {
            return Ok(false);
        }
        record.continuation_taken = true;
        save_record(&self.dirs, &record)?;
        Ok(true)
    }

    /// The caller holds the claim until it durably saves the stable job in the destination's
    /// workspace. A crash before that point releases the lock and leaves the checkpoint pending.
    pub fn installed(&self, claim: &HandoffClaim) -> Result<()> {
        let _lock = self.dirs.config_lock()?;
        let job = &claim.handoff.job;
        let mut record = local_record(&self.dirs, job)?.context("the job has no local grant")?;
        ensure!(
            record.phase != Phase::Released && record.grant.request == claim.handoff.request,
            "the job has a different owner"
        );
        if record.phase == Phase::Pending {
            record.phase = Phase::Installed;
            save_record(&self.dirs, &record)?;
        }
        discard_package(&self.dirs, &record.grant)
    }
}

/// Serialize overlapping pulls and push retries. The receiver can answer from its durable
/// landing receipt even after the sender loses the Git connection or the final response.
pub(super) fn landing_lock(
    dirs: &Dirs,
    peer: &Peer,
    snapshot: &SnapshotId,
) -> Result<(PathBuf, File)> {
    let path = landing_path(dirs, peer, snapshot);
    let lock = open_lock(&path.with_extension("lock"))?;
    flock(&lock, libc::LOCK_EX)?;
    Ok((path, lock))
}

pub(super) fn landing_path(dirs: &Dirs, peer: &Peer, snapshot: &SnapshotId) -> PathBuf {
    dirs.root
        .join("landings")
        .join(peer.device.to_string())
        .join(format!("{snapshot}.json"))
}
