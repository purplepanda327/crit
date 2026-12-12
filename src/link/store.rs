use super::{
    DeviceId, JobId, JobState, PeerView, ProjectView, RequestId, SnapshotId, Summary,
    projects::{self, Project, ProjectKey},
    protocol,
    requests::Note,
    sync::Outcome,
    valid_hex,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const INVITE_TTL: Duration = Duration::from_secs(600);
/// Notes one peer may leave waiting for this profile's window.
const MAX_INBOX: usize = 64;

#[derive(Deserialize, Serialize, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Peer {
    pub device: DeviceId,
    pub label: String,
    pub work: bool,
    /// Local authorization for this exact pairing. Older windows still read link.json.
    #[serde(skip)]
    pub work_trusted: bool,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
}

impl Peer {
    pub fn allows_job(&self, local_work: bool, job_work: bool) -> bool {
        super::allows_job(local_work, self.work, self.work_trusted, job_work)
    }

    pub fn can_control(&self, local_work: bool) -> bool {
        self.allows_job(local_work, false)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub device: DeviceId,
    pub work: bool,
    pub peers: Vec<Peer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<Project>,
    /// Keep the classification after unlink. An older window that cannot enforce
    /// work-project access must reject this config instead of sharing it as personal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work_projects: Vec<Project>,
}

impl Config {
    pub fn work_checkout(&self, path: &Path) -> bool {
        self.work
            || self
                .work_projects
                .iter()
                .any(|project| Path::new(&project.path) == path)
    }

    pub fn project_is_work(&self, key: &ProjectKey) -> bool {
        self.work
            || self.work_projects.iter().any(|project| project.key == *key)
            || self
                .projects
                .iter()
                .any(|project| project.key == *key && self.work_checkout(Path::new(&project.path)))
    }

    pub fn can_share_project(&self, peer: &Peer, key: &ProjectKey) -> bool {
        if self.work || peer.work {
            peer.work_trusted
                && self.project_is_work(key)
                && self.projects.iter().any(|project| project.key == *key)
        } else {
            !self.project_is_work(key)
        }
    }

    fn validate(&self) -> Result<()> {
        for (i, peer) in self.peers.iter().enumerate() {
            label_valid(&peer.label)?;
            ensure!(
                peer.device != self.device,
                "cannot link to this environment"
            );
            ensure!(valid_hex(&peer.key, 64), "invalid peer key");
            if let Some(command) = &peer.command {
                command_valid(command)?;
            }
            ensure!(
                !self.peers[..i]
                    .iter()
                    .any(|p| p.label == peer.label || p.device == peer.device),
                "duplicate link peer label or device"
            );
        }
        ensure!(
            !self.work
                || self
                    .projects
                    .iter()
                    .all(|project| self.work_projects.iter().any(|p| p == project)),
            "work projects must be classified before linking"
        );
        projects::validate(&self.projects)?;
        projects::validate(&self.work_projects)?;
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Invite {
    hash: String,
    label: String,
    expires_ms: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Activity {
    jobs: Vec<Summary>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Status {
    received_ms: u64,
    jobs: Vec<Summary>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HostCapacity {
    received_ms: u64,
    cpus: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PeerProjects {
    projects: Vec<Project>,
}

/// A note and when it entered its spool.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Spooled {
    ms: u64,
    note: Note,
}

/// A snapshot that waits for a peer to fetch it.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Offer {
    pub project: ProjectKey,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work: bool,
    /// A checkout of the repository that holds the snapshot.
    pub checkout: String,
    /// Whether an agent's chat waits with the snapshot, in the file beside this one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat: bool,
}

#[derive(Clone)]
pub(super) struct Dirs {
    pub config: PathBuf,
    /// Link state belongs to the config profile even when two profiles use one XDG_STATE_HOME.
    pub root: PathBuf,
    #[cfg(test)]
    pub state: PathBuf,
}

impl Dirs {
    pub fn new(config: &Path, state: &Path) -> Self {
        Self {
            config: config.to_owned(),
            root: state.join("link").join(format!(
                "{:x}",
                Sha256::digest(config.as_os_str().as_encoded_bytes())
            )),
            #[cfg(test)]
            state: state.to_owned(),
        }
    }

    pub(super) fn watch_ownership(&self) -> Watch {
        Watch::new(self.root.join("ownership"))
    }

    pub(super) fn watch_config(&self) -> ConfigWatch {
        ConfigWatch {
            profile: Watch::new(self.config_path()),
            access: Watch::new(self.work_access_path()),
        }
    }

    pub(super) fn watch_activity(&self) -> ActivityWatch {
        ActivityWatch {
            saved: Watch::new(self.activity_path()),
            saved_lease: self.publisher_path(),
            windows: Watch::new(self.windows_path()),
            ownership: Watch::new(self.root.join("ownership")),
            saved_live: None,
            leases: Vec::new(),
        }
    }

    fn config_path(&self) -> PathBuf {
        self.config.join("link.json")
    }

    fn publisher_path(&self) -> PathBuf {
        self.root.join("publisher.lock")
    }

    pub(super) fn activity_path(&self) -> PathBuf {
        self.root.join("activity.json")
    }

    fn windows_path(&self) -> PathBuf {
        self.root.join("windows")
    }

    fn invites_path(&self) -> PathBuf {
        self.root.join("invites.json")
    }

    fn peer_path(&self, device: &DeviceId) -> PathBuf {
        self.root.join("peers").join(format!("{device}.json"))
    }

    fn capacity_path(&self, device: &DeviceId) -> PathBuf {
        self.root.join("capacity").join(format!("{device}.json"))
    }

    fn peer_projects_path(&self, device: &DeviceId) -> PathBuf {
        self.root.join("projects").join(format!("{device}.json"))
    }

    fn offers_path(&self, device: &DeviceId) -> PathBuf {
        self.root.join("offers").join(device.to_string())
    }

    fn offer_path(&self, device: &DeviceId, snapshot: &SnapshotId) -> PathBuf {
        self.offers_path(device).join(format!("{snapshot}.json"))
    }

    pub(super) fn offer_chat_path(&self, device: &DeviceId, snapshot: &SnapshotId) -> PathBuf {
        self.offers_path(device).join(format!("{snapshot}.chat"))
    }

    fn result_path(&self, snapshot: &SnapshotId) -> PathBuf {
        self.root.join("results").join(format!("{snapshot}.json"))
    }

    /// Notes that wait for the connection to `device` (`outbox`) or, having come from it,
    /// for this profile's window (`inbox`).
    fn spool_path(&self, spool: &str, device: &DeviceId) -> PathBuf {
        self.root.join(spool).join(device.to_string())
    }

    pub fn config(&self) -> Result<Option<Config>> {
        let path = self.config_path();
        let mut config: Option<Config> = read_json(&path)?;
        if let Some(config) = &mut config {
            config
                .validate()
                .with_context(|| format!("invalid config in {}", path.display()))?;
            if let Some(grants) = read_json::<BTreeMap<DeviceId, String>>(&self.work_access_path())?
            {
                for peer in &mut config.peers {
                    peer.work_trusted = (config.work || peer.work)
                        && grants
                            .get(&peer.device)
                            .is_some_and(|key| *key == hash(&peer.key));
                }
            }
        }
        Ok(config)
    }

    fn work_access_path(&self) -> PathBuf {
        self.config.join("work-access.json")
    }

    pub(super) fn work_ready(&self, peer: &Peer) -> Result<bool> {
        Ok(peer.work_trusted && super::ownership::has_capability(self, peer)?)
    }

    pub fn trust_work(&self, label: &str, allow: bool) -> Result<()> {
        let _lock = self.config_lock()?;
        let config = self.initialized()?;
        let peer = config
            .peers
            .iter()
            .find(|peer| peer.label == label)
            .context("no paired device with that label")?;
        ensure!(
            config.work || peer.work,
            "choose a pairing with a work profile"
        );
        self.set_work_access(peer, allow)
    }

    /// Retire a legacy personal grant only after the named replacement has negotiated
    /// mutual work access with this exact host. The personal status pairing survives.
    pub(super) fn retire_personal(
        &self,
        host: &DeviceId,
        replacement: &DeviceId,
        label: &str,
    ) -> Result<()> {
        let _lock = self.config_lock()?;
        let config = self.initialized()?;
        ensure!(
            config.work && config.device == *host,
            "the destination work profile changed"
        );
        let successor = config
            .peers
            .iter()
            .find(|p| p.device == *replacement && p.work)
            .context("the replacement work identity is missing")?;
        ensure!(
            self.work_ready(successor)?,
            "the replacement work login has not verified mutual access"
        );
        let old = config
            .peers
            .iter()
            .find(|p| p.label == label)
            .context("the old personal peer label was not found")?;
        ensure!(
            !old.work,
            "select the old personal identity, not a work identity"
        );
        self.set_work_access(old, false)
    }

    // Caller holds the profile lock and has checked this exact pairing.
    fn set_work_access(&self, peer: &Peer, allow: bool) -> Result<()> {
        if peer.work_trusted == allow {
            return Ok(());
        }
        let path = self.work_access_path();
        let mut grants: BTreeMap<DeviceId, String> = read_json(&path)?.unwrap_or_default();
        if allow {
            grants.insert(peer.device.clone(), hash(&peer.key));
        } else {
            grants.remove(&peer.device);
        }
        for cached in [
            super::ownership::capability_path(self, peer),
            self.peer_projects_path(&peer.device),
        ] {
            if let Err(e) = fs::remove_file(cached)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        }
        write_json(&path, &grants, true)?;
        self.notify_unpair();
        Ok(())
    }

    fn initialized(&self) -> Result<Config> {
        self.config()?.context("run crit link init first")
    }

    pub(super) fn config_lock(&self) -> Result<File> {
        let lock = self.config.join("link.lock");
        let file = open_lock(&lock)?;
        flock(&file, libc::LOCK_EX).with_context(|| format!("locking {}", lock.display()))?;
        Ok(file)
    }

    pub fn init(&self, work: bool, hostname: impl FnOnce() -> Result<String>) -> Result<()> {
        self.initialize(work, hostname, false)
    }

    pub(super) fn initialize(
        &self,
        work: bool,
        hostname: impl FnOnce() -> Result<String>,
        reuse: bool,
    ) -> Result<()> {
        if !work {
            ensure!(
                hostname()? != "workbox",
                "workbox requires crit link init --work"
            );
        }
        let _lock = self.config_lock()?;
        if let Some(config) = self.config()? {
            ensure!(reuse, "link is already initialized");
            ensure!(
                config.work == work,
                "this login already has a {} Crit identity; use the other OS login",
                super::class(config.work)
            );
            return Ok(());
        }
        let config = Config {
            device: DeviceId::try_from(random_hex::<16>()?)?,
            work,
            peers: Vec::new(),
            projects: Vec::new(),
            work_projects: Vec::new(),
        };
        write_json(&self.config_path(), &config, true)
    }

    /// Commit an SSH-authorized peer under the same lock as invite pairing and grants.
    /// The endpoint that supplies the key commits first, so a retry can finish either side.
    pub(super) fn save_ssh_peer(
        &self,
        local: &DeviceId,
        remote: &super::connect::Endpoint,
        key: Option<&str>,
        route: Option<&[String]>,
        grant: bool,
    ) -> Result<Peer> {
        let _lock = self.config_lock()?;
        let mut config = self.initialized()?;
        ensure!(
            config.device == *local,
            "the local Crit identity changed during setup"
        );
        let existing = remote.lookup(&config)?;
        let peer = match existing {
            Some(peer) => {
                ensure!(
                    key.is_none_or(|k| secret_eq(k, &peer.key)),
                    "pairing keys disagree; review this peer with crit link status"
                );
                peer.clone()
            }
            None => {
                let invites: Vec<Invite> = read_json(&self.invites_path())?.unwrap_or_default();
                ensure!(
                    !invites.iter().any(
                        |i| i.label == remote.label && i.expires_ms > millis(SystemTime::now())
                    ),
                    "that peer label has an outstanding invite; choose another label or let the invite expire"
                );
                Peer {
                    device: remote.device.clone(),
                    label: remote.label.clone(),
                    work: remote.work,
                    work_trusted: false,
                    key: match key {
                        Some(key) => key.to_owned(),
                        None => random_hex::<32>()?,
                    },
                    // A new pair needs its original route to resume an interrupted key exchange.
                    // An existing pair keeps its last route until verification succeeds.
                    command: route.map(<[String]>::to_vec),
                }
            }
        };
        if existing != Some(&peer) {
            config.peers.retain(|p| p.device != remote.device);
            config.peers.push(peer.clone());
            config.validate()?;
            write_json(&self.config_path(), &config, true)?;
        }
        if grant {
            ensure!(
                config.work && peer.work,
                "work access requires two work profiles"
            );
            self.set_work_access(&peer, true)?;
        }
        Ok(peer)
    }

    pub(super) fn confirm_ssh_route(
        &self,
        local: &DeviceId,
        prior: &Peer,
        route: &[String],
        grant: bool,
    ) -> Result<Peer> {
        let _lock = self.config_lock()?;
        let mut config = self.initialized()?;
        ensure!(
            config.device == *local,
            "the local profile changed during SSH verification"
        );
        let peer = config
            .peers
            .iter_mut()
            .find(|peer| {
                peer.device == prior.device
                    && peer.work == prior.work
                    && secret_eq(&peer.key, &prior.key)
            })
            .context("the pairing changed during SSH verification")?;
        ensure!(
            peer.work_trusted == prior.work_trusted || (grant && peer.work_trusted),
            "work access changed during SSH verification"
        );
        let mut confirmed = peer.clone();
        if confirmed.command.as_deref() != Some(route) {
            confirmed.command = Some(route.to_vec());
            *peer = confirmed.clone();
            write_json(&self.config_path(), &config, true)?;
        }
        if grant {
            self.set_work_access(&confirmed, true)?;
            confirmed.work_trusted = true;
        }
        Ok(confirmed)
    }

    pub fn invite(&self, label: &str, now: SystemTime) -> Result<String> {
        label_valid(label)?;
        let _lock = self.config_lock()?;
        let config = self.initialized()?;
        let path = self.invites_path();
        let mut invites: Vec<Invite> = read_json(&path)?.unwrap_or_default();
        let now = millis(now);
        invites.retain(|invite| invite.expires_ms > now);
        ensure!(
            !config.peers.iter().any(|p| p.label == label)
                && !invites.iter().any(|i| i.label == label),
            "link label already in use"
        );
        let code = random_hex::<16>()?;
        invites.push(Invite {
            hash: hash(&code),
            label: label.to_owned(),
            expires_ms: now.saturating_add(INVITE_TTL.as_millis() as u64),
        });
        write_json(&path, &invites, true)?;
        Ok(code)
    }

    pub fn prepare_pair(&self, label: &str, command: &[String], now: SystemTime) -> Result<Config> {
        label_valid(label)?;
        command_valid(command)?;
        let config = self.initialized()?;
        ensure!(
            !config.peers.iter().any(|p| p.label == label),
            "link label already in use"
        );
        let invites: Vec<Invite> = read_json(&self.invites_path())?.unwrap_or_default();
        ensure!(
            !invites
                .iter()
                .any(|i| i.label == label && i.expires_ms > millis(now)),
            "link label already in use"
        );
        Ok(config)
    }

    pub fn finish_pair(&self, peer: Peer, now: SystemTime) -> Result<()> {
        let _lock = self.config_lock()?;
        let mut config = self.initialized()?;
        let invites: Vec<Invite> = read_json(&self.invites_path())?.unwrap_or_default();
        ensure!(
            !invites
                .iter()
                .any(|i| i.label == peer.label && i.expires_ms > millis(now)),
            "link label already in use"
        );
        config.peers.push(peer);
        config.validate()?;
        write_json(&self.config_path(), &config, true)
    }

    pub fn accept_pair(
        &self,
        device: DeviceId,
        work: bool,
        code: &str,
        now: SystemTime,
    ) -> Result<(Config, String)> {
        // Don't create a config lock for unauthenticated traffic to an unenrolled profile.
        self.initialized()?;
        let _lock = self.config_lock()?;
        let mut config = self.initialized()?;
        ensure!(
            config.device != device && !config.peers.iter().any(|p| p.device == device),
            "link refused"
        );
        let path = self.invites_path();
        let mut invites: Vec<Invite> = read_json(&path)?.unwrap_or_default();
        let hash = hash(code);
        let index = invites
            .iter()
            .position(|invite| invite.expires_ms > millis(now) && secret_eq(&invite.hash, &hash))
            .context("link refused")?;
        let invite = invites.remove(index);
        let key = random_hex::<32>()?;
        config.peers.push(Peer {
            device,
            label: invite.label,
            work,
            work_trusted: false,
            key: key.clone(),
            command: None,
        });
        config.validate()?;
        // If config persistence fails, burn the code rather than allowing a replay.
        write_json(&path, &invites, true)?;
        write_json(&self.config_path(), &config, true)?;
        Ok((config, key))
    }

    pub fn unpair(&self, label: &str) -> Result<()> {
        label_valid(label)?;
        let _lock = self.config_lock()?;
        let mut config = self.initialized()?;
        let index = config
            .peers
            .iter()
            .position(|peer| peer.label == label)
            .context("no peer with that label")?;
        let peer = config.peers.remove(index);
        let access = self.work_access_path();
        if let Some(mut grants) = read_json::<BTreeMap<DeviceId, String>>(&access)?
            && grants.remove(&peer.device).is_some()
        {
            write_json(&access, &grants, true)?;
        }
        for path in [
            self.peer_path(&peer.device),
            self.capacity_path(&peer.device),
            self.peer_projects_path(&peer.device),
        ] {
            match fs::remove_file(&path) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => {
                    return Err(error).with_context(|| format!("removing {}", path.display()));
                }
            }
        }
        for spool in ["outbox", "inbox"] {
            let _ = fs::remove_dir_all(self.spool_path(spool, &peer.device));
        }
        let _ = fs::remove_dir_all(self.offers_path(&peer.device));
        write_json(&self.config_path(), &config, true)?;
        self.notify_unpair();
        Ok(())
    }

    pub fn try_lead(&self) -> Result<Option<File>> {
        let file = open_lock(&self.root.join("dialer.lock"))?;
        Ok(try_lock(&file, libc::LOCK_EX)?.then_some(file))
    }

    pub(super) fn drain_lease(&self) -> Result<File> {
        let file = open_lock(&self.root.join("drain.lock"))?;
        flock(&file, libc::LOCK_SH)?;
        Ok(file)
    }

    /// Automatic launches and durable handoffs need a window that can save its workspace.
    pub(super) fn accepts_placement(&self) -> Result<bool> {
        if !held(&self.publisher_path())? {
            return Ok(false);
        }
        match File::open(self.root.join("drain.lock")) {
            Ok(file) => try_lock(&file, libc::LOCK_EX),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    pub fn publisher_present(&self) -> Result<bool> {
        if held(&self.publisher_path())? {
            return Ok(true);
        }
        for path in window_locks(&self.windows_path())? {
            if held(&path)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn register(&self, saved: bool) -> Result<WindowActivity> {
        if saved {
            let lock = open_lock(&self.publisher_path())?;
            // The caller already owns the exclusive workspace lock. A probe
            // may briefly hold this file shared; don't fail enrollment on it.
            flock(&lock, libc::LOCK_EX)?;
            return Ok(WindowActivity {
                path: self.activity_path(),
                ephemeral: None,
                _lease: lock,
            });
        }
        let directory = self.windows_path();
        fs::create_dir_all(&directory)?;
        let temp = tempfile::NamedTempFile::new_in(&directory)?;
        flock(temp.as_file(), libc::LOCK_EX)?;
        // Make the lease discoverable only after locking it. A reaper can never
        // mistake a window that is starting up for one that just crashed.
        let lease = directory.join(format!("{}.lock", random_hex::<16>()?));
        let lock = temp.persist_noclobber(&lease)?;
        Ok(WindowActivity {
            path: lease.with_extension("json"),
            ephemeral: Some(lease),
            _lease: lock,
        })
    }

    pub fn saved_activity(&self) -> Result<Vec<Summary>> {
        read_activity(&self.activity_path())
    }

    pub(super) fn work_job_ids(&self) -> Result<BTreeSet<JobId>> {
        Ok(read_json(&self.root.join("work-jobs.json"))?.unwrap_or_default())
    }

    /// A mixed-use profile can reopen a saved job before its project is available.
    /// Remember work classification before publishing that job or serving its terminal.
    pub(super) fn classify_jobs(&self, jobs: &mut [Summary]) -> Result<()> {
        let mut marked = self.work_job_ids()?;
        if jobs.iter().any(|job| job.work && !marked.contains(&job.id)) {
            let _lock = self.config_lock()?;
            marked = self.work_job_ids()?;
            let before = marked.len();
            marked.extend(jobs.iter().filter(|job| job.work).map(|job| job.id.clone()));
            if before != marked.len() {
                write_json(&self.root.join("work-jobs.json"), &marked, true)?;
                self.notify_unpair();
            }
        }
        for job in jobs {
            job.work |= marked.contains(&job.id);
        }
        Ok(())
    }

    pub fn outgoing(&self, work: bool, running: bool) -> Result<Vec<Summary>> {
        let mut jobs = self.saved_activity()?;
        if !running || !held(&self.publisher_path())? {
            for job in &mut jobs {
                job.state = JobState::Stopped;
            }
        }
        if running {
            for lease in window_locks(&self.windows_path())? {
                if held(&lease)? {
                    jobs.extend(read_activity(&lease.with_extension("json"))?);
                }
            }
        }
        super::ownership::reconcile_local(self, &mut jobs)?;
        if !work {
            let marked = self.work_job_ids()?;
            for job in &mut jobs {
                job.work |= marked.contains(&job.id);
            }
        }
        protocol::validate_inventory(&mut jobs, work)?;
        Ok(jobs)
    }

    pub fn receive(
        &self,
        peer: &Peer,
        jobs: Vec<Summary>,
        cpus: Option<u16>,
        now: SystemTime,
    ) -> Result<bool> {
        let _lock = self.config_lock()?;
        if !self.initialized()?.peers.contains(peer) {
            return Ok(false);
        }
        let received_ms = millis(now);
        // Keep the v1 status file readable by older windows during rolling upgrades.
        let capacity = self.capacity_path(&peer.device);
        if let Some(cpus) = cpus {
            write_json(&capacity, &HostCapacity { received_ms, cpus }, false)?;
        } else if let Err(error) = fs::remove_file(&capacity)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error.into());
        }
        write_json(
            &self.peer_path(&peer.device),
            &Status { received_ms, jobs },
            false,
        )?;
        Ok(true)
    }

    pub fn view(&self, config: &Config, now: SystemTime, stale: Duration) -> Result<Vec<PeerView>> {
        let mut peers = config
            .peers
            .iter()
            .map(|peer| {
                let (reachable, jobs) = self.peer_status(peer)?.map_or_else(
                    || (false, Vec::new()),
                    |status| (status.reachable(now, stale), status.jobs),
                );
                Ok(PeerView {
                    device: peer.device.clone(),
                    label: peer.label.clone(),
                    work: peer.work,
                    work_trusted: self.work_ready(peer)?,
                    reachable,
                    jobs,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        super::ownership::reconcile_peers(self, &mut peers)?;
        Ok(peers)
    }

    fn peer_status(&self, peer: &Peer) -> Result<Option<Status>> {
        let mut status: Option<Status> = read_json(&self.peer_path(&peer.device))?;
        if let Some(status) = &mut status {
            protocol::validate_jobs(&mut status.jobs, peer.work)?;
        }
        Ok(status)
    }

    /// Links a project to its checkout here. Returns the checkout it was linked to before.
    pub fn link_project(&self, project: Project) -> Result<Option<String>> {
        self.link_classified_project(project, false)
    }

    pub fn link_classified_project(&self, project: Project, work: bool) -> Result<Option<String>> {
        let _lock = self.config_lock()?;
        self.link_project_locked(project, work)
    }

    /// The caller holds config_lock across validation and enrollment.
    pub(super) fn link_project_locked(
        &self,
        project: Project,
        work: bool,
    ) -> Result<Option<String>> {
        let mut config = self.initialized()?;
        if config.work {
            ensure!(
                config.peers.iter().any(|p| p.work_trusted),
                "work profiles cannot link projects without a trusted work peer"
            );
        }
        if work
            || config.project_is_work(&project.key)
            || config.work_projects.iter().any(|p| p.path == project.path)
        {
            if let Some(known) = config
                .work_projects
                .iter_mut()
                .find(|p| p.key == project.key)
            {
                known.path.clone_from(&project.path);
            } else {
                config.work_projects.push(project.clone());
            }
        }
        // A repository created anew in the same folder replaces the one linked there.
        config
            .projects
            .retain(|linked| linked.key == project.key || linked.path != project.path);
        let previous = match config
            .projects
            .iter_mut()
            .find(|linked| linked.key == project.key)
        {
            Some(linked) => {
                let previous = std::mem::replace(&mut linked.path, project.path);
                (previous != linked.path).then_some(previous)
            }
            None => {
                config.projects.push(project);
                None
            }
        };
        config.validate()?;
        write_json(&self.config_path(), &config, true)?;
        self.notify_unpair();
        Ok(previous)
    }

    pub fn unlink_project(&self, path: &str) -> Result<()> {
        let _lock = self.config_lock()?;
        let mut config = self.initialized()?;
        let index = config
            .projects
            .iter()
            .position(|linked| linked.path == path)
            .context("no project is linked at that path")?;
        config.projects.remove(index);
        write_json(&self.config_path(), &config, true)
    }

    pub fn receive_projects(&self, peer: &Peer, mut projects: Vec<Project>) -> Result<()> {
        let _lock = self.config_lock()?;
        let config = self.initialized()?;
        if config.peers.contains(peer) && peer.can_control(config.work) {
            if !config.work && !peer.work {
                projects.retain(|project| !config.project_is_work(&project.key));
            }
            write_json(
                &self.peer_projects_path(&peer.device),
                &PeerProjects { projects },
                false,
            )?;
        }
        Ok(())
    }

    fn peer_projects(&self, peer: &Peer) -> Result<Vec<Project>> {
        let cached: Option<PeerProjects> = read_json(&self.peer_projects_path(&peer.device))?;
        let projects = cached.map_or_else(Vec::new, |cached| cached.projects);
        projects::validate(&projects)?;
        Ok(projects)
    }

    /// Every project linked here or on a personal peer: this profile's first, in link order.
    pub fn projects(&self, config: &Config) -> Result<Vec<ProjectView>> {
        let mut peers = Vec::new();
        for peer in &config.peers {
            if (!config.work && !peer.work) || self.work_ready(peer)? {
                peers.push((peer.label.as_str(), self.peer_projects(peer)?));
            }
        }
        let mut keys: Vec<_> = config.projects.iter().map(|project| &project.key).collect();
        for project in peers.iter().flat_map(|(_, projects)| projects) {
            if !keys.contains(&&project.key) {
                keys.push(&project.key);
            }
        }
        let path = |projects: &[Project], key: &ProjectKey| {
            projects
                .iter()
                .find(|project| project.key == *key)
                .map(|project| project.path.clone())
        };
        Ok(keys
            .into_iter()
            .map(|key| ProjectView {
                path: path(&config.projects, key),
                peers: peers
                    .iter()
                    .map(|(label, projects)| ((*label).to_owned(), path(projects, key)))
                    .collect(),
            })
            .collect())
    }

    /// The personal peers that linked the project `key`.
    pub fn holders(
        &self,
        config: &Config,
        key: &ProjectKey,
        now: SystemTime,
        stale: Duration,
    ) -> Result<Vec<super::Host>> {
        let mut hosts = Vec::new();
        for peer in config
            .peers
            .iter()
            .filter(|peer| config.can_share_project(peer, key))
        {
            if (config.work || peer.work) && !self.work_ready(peer)? {
                continue;
            }
            if self
                .peer_projects(peer)?
                .iter()
                .any(|project| project.key == *key)
            {
                let status = self.peer_status(peer)?;
                let reachable = status.as_ref().is_some_and(|s| s.reachable(now, stale));
                let capacity = match &status {
                    Some(status) if reachable => {
                        read_json::<HostCapacity>(&self.capacity_path(&peer.device))?
                            .filter(|sample| sample.received_ms == status.received_ms)
                            .map(|sample| super::Capacity::new(sample.cpus, &status.jobs))
                    }
                    _ => None,
                };
                hosts.push(super::Host {
                    device: peer.device.clone(),
                    label: peer.label.clone(),
                    reachable,
                    capacity,
                });
            }
        }
        Ok(hosts)
    }

    pub(super) fn watch_offers(&self, device: &DeviceId) -> Watch {
        Watch::new(self.offers_path(device))
    }

    pub fn offers(&self, device: &DeviceId) -> Result<Vec<(SnapshotId, Offer)>> {
        let directory = self.offers_path(device);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", directory.display()));
            }
        };
        let mut offers = Vec::new();
        for entry in entries {
            // A file that is still being written has a temporary name.
            let name = entry?.file_name();
            let snapshot = name.to_str().and_then(|name| name.strip_suffix(".json"));
            if let Some(snapshot) = snapshot.and_then(|snapshot| snapshot.parse().ok())
                && let Some(offer) = self.offer(device, &snapshot)?
            {
                offers.push((snapshot, offer));
            }
        }
        Ok(offers)
    }

    pub fn offer(&self, device: &DeviceId, snapshot: &SnapshotId) -> Result<Option<Offer>> {
        read_json(&self.offer_path(device, snapshot))
    }

    pub fn write_offer(
        &self,
        device: &DeviceId,
        snapshot: &SnapshotId,
        offer: &Offer,
    ) -> Result<()> {
        write_json(&self.offer_path(device, snapshot), offer, false)
    }

    /// Keeps the chat that goes with an offered snapshot, as `write` writes it.
    pub fn write_offer_chat(
        &self,
        device: &DeviceId,
        snapshot: &SnapshotId,
        write: impl FnOnce(&File) -> Result<()>,
    ) -> Result<()> {
        let path = self.offer_chat_path(device, snapshot);
        let directory = path.parent().unwrap();
        fs::create_dir_all(directory)?;
        let file = tempfile::NamedTempFile::new_in(directory)?;
        write(file.as_file())?;
        file.persist(&path)?;
        Ok(())
    }

    pub fn remove_offer(&self, device: &DeviceId, snapshot: &SnapshotId) {
        let _ = fs::remove_file(self.offer_path(device, snapshot));
        let _ = fs::remove_file(self.offer_chat_path(device, snapshot));
    }

    pub fn write_result(&self, snapshot: &SnapshotId, outcome: &Outcome) -> Result<()> {
        write_json(&self.result_path(snapshot), outcome, false)
    }

    pub fn take_result(&self, snapshot: &SnapshotId) -> Result<Option<Outcome>> {
        let path = self.result_path(snapshot);
        let outcome = read_json(&path)?;
        if outcome.is_some() {
            let _ = fs::remove_file(&path);
        }
        Ok(outcome)
    }

    pub(super) fn watch_outbox(&self, device: &DeviceId) -> Watch {
        Watch::new(self.spool_path("outbox", device))
    }

    /// Queues a note for the endpoint that holds the connection to `device`.
    pub fn post(&self, device: &DeviceId, note: Note, now: SystemTime) -> Result<()> {
        let path = self
            .spool_path("outbox", device)
            .join(format!("{}.json", note.request()));
        let ms = millis(now);
        write_json(&path, &Spooled { ms, note }, false)
    }

    /// Withdraws a queued note that no endpoint has sent.
    pub fn retract(&self, device: &DeviceId, request: &RequestId) {
        let _ = fs::remove_file(
            self.spool_path("outbox", device)
                .join(format!("{request}.json")),
        );
    }

    /// The notes queued for `device`, oldest first. Each is returned once.
    pub fn take_outbox(&self, device: &DeviceId, now: SystemTime) -> Result<Vec<Note>> {
        drain(&self.spool_path("outbox", device), now, |_| true)
    }

    /// Keeps a peer's note for this profile's window. False when its spool is full.
    pub fn deliver(&self, device: &DeviceId, note: Note, now: SystemTime) -> Result<bool> {
        let directory = self.spool_path("inbox", device);
        let waiting = fs::read_dir(&directory).map_or(0, Iterator::count);
        if waiting >= MAX_INBOX {
            return Ok(false);
        }
        let path = directory.join(format!("{}.json", note.request()));
        let ms = millis(now);
        write_json(&path, &Spooled { ms, note }, false)?;
        Ok(true)
    }

    /// The notes from `device` that `wanted` accepts, oldest first. Each is returned once;
    /// the others stay until their time is up.
    pub fn take_inbox(
        &self,
        device: &DeviceId,
        now: SystemTime,
        wanted: impl Fn(&Note) -> bool,
    ) -> Result<Vec<Note>> {
        drain(&self.spool_path("inbox", device), now, wanted)
    }

    pub fn watch_peer(&self, peer: &Peer) -> PeerWatch {
        PeerWatch {
            revision: Watch::new(self.peer_path(&peer.device)),
            status: None,
            reachable: false,
        }
    }

    fn watchers(&self) -> PathBuf {
        self.config.join("link-watchers")
    }

    pub fn subscribe_unpair(&self) -> Result<Subscription> {
        let _lock = self.config_lock()?;
        let root = self.watchers();
        fs::create_dir_all(&root)?;
        let dir = tempfile::tempdir_in(&root)?;
        let path = dir.path().join("wake");
        let name =
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))?;
        if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } == -1 {
            return Err(io::Error::last_os_error()).context("creating link notification FIFO");
        }
        let open = |reading| {
            OpenOptions::new()
                .read(reading)
                .write(!reading)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(&path)
                .context("opening link notification FIFO")
        };
        let reader = open(true)?;
        Ok(Subscription {
            _keep_open: open(false)?,
            reader,
            _dir: dir,
        })
    }

    fn notify_unpair(&self) {
        // Each watcher has its own FIFO; a single pipe would wake only one serve process.
        let Ok(entries) = fs::read_dir(self.watchers()) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path().join("wake");
            match OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(&path)
            {
                Ok(mut writer) => {
                    let _ = writer.write(b"\n");
                }
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    // A crashed process left a FIFO with no reader.
                    let _ = fs::remove_file(&path);
                    let _ = fs::remove_dir(entry.path());
                }
                Err(_) => {}
            }
        }
    }
}

/// A saved workspace leaves its last job IDs behind. An independent window's
/// rows die with its lease, even if the process never runs its destructors.
pub(super) struct WindowActivity {
    path: PathBuf,
    ephemeral: Option<PathBuf>,
    _lease: File,
}

impl WindowActivity {
    pub fn write(&self, jobs: &[Summary]) -> Result<()> {
        #[derive(Serialize)]
        struct Rows<'a> {
            jobs: &'a [Summary],
        }
        write_json(&self.path, &Rows { jobs }, false)
    }
}

impl Drop for WindowActivity {
    fn drop(&mut self) {
        if let Some(lease) = &self.ephemeral {
            let _ = fs::remove_file(&self.path);
            let _ = fs::remove_file(lease);
        }
    }
}

fn read_activity(path: &Path) -> Result<Vec<Summary>> {
    Ok(read_json::<Activity>(path)?.map_or_else(Vec::new, |activity| activity.jobs))
}

fn held(path: &Path) -> Result<bool> {
    match File::open(path) {
        Ok(file) => Ok(!try_lock(&file, libc::LOCK_SH)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("opening {}", path.display())),
    }
}

fn window_locks(directory: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", directory.display()));
        }
    };
    let mut locks = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "lock") {
            locks.push(path);
        }
    }
    Ok(locks)
}

pub(super) struct ActivityWatch {
    saved: Watch,
    saved_lease: PathBuf,
    windows: Watch,
    ownership: Watch,
    saved_live: Option<bool>,
    leases: Vec<PathBuf>,
}

impl ActivityWatch {
    pub fn changed(&mut self) -> Result<bool> {
        let mut changed = self.saved.changed()?;
        changed |= self.ownership.changed()?;
        let live = held(&self.saved_lease)?;
        changed |= self.saved_live.replace(live) != Some(live);
        if self.windows.changed()? {
            self.leases = window_locks(&self.windows.path)?;
            changed = true;
        }
        // Atomic snapshot replacement changes the directory revision; a crash
        // does not. The kernel releases that window's unique lease instead.
        for path in &self.leases {
            if !held(path)? {
                let _ = fs::remove_file(path.with_extension("json"));
                let _ = fs::remove_file(path);
                changed = true;
            }
        }
        Ok(changed)
    }
}

/// Removes and returns the notes in `directory` that `wanted` accepts, oldest first. A note
/// past its time, or one that cannot be read, is removed without being returned.
fn drain(directory: &Path, now: SystemTime, wanted: impl Fn(&Note) -> bool) -> Result<Vec<Note>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", directory.display()));
        }
    };
    let now = millis(now);
    let mut notes = Vec::new();
    for entry in entries {
        // A file that is still being written has a temporary name.
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let spooled = read_json::<Spooled>(&path).ok().flatten();
        let fresh = spooled.as_ref().is_some_and(|spooled| {
            Duration::from_millis(now.saturating_sub(spooled.ms)) < spooled.note.ttl()
        });
        match spooled {
            Some(spooled) if fresh && !wanted(&spooled.note) => continue,
            Some(spooled) if fresh => {
                // Claim before returning: overlapping spool readers cannot both
                // dispatch the same request at a leader handover.
                if fs::remove_file(&path).is_ok() {
                    notes.push((spooled.ms, spooled.note));
                }
                continue;
            }
            _ => (),
        }
        let _ = fs::remove_file(&path);
    }
    notes.sort_by_key(|(ms, _)| *ms);
    Ok(notes.into_iter().map(|(_, note)| note).collect())
}

pub(super) struct Subscription {
    _keep_open: File,
    reader: File,
    _dir: tempfile::TempDir,
}

impl Subscription {
    pub fn fd(&self) -> libc::c_int {
        self.reader.as_raw_fd()
    }

    pub fn drain(&self) {
        let mut reader = &self.reader;
        let mut bytes = [0; 256];
        while matches!(reader.read(&mut bytes), Ok(n) if n > 0) {}
    }
}

impl Status {
    fn reachable(&self, now: SystemTime, stale: Duration) -> bool {
        millis(now)
            .checked_sub(self.received_ms)
            .is_some_and(|age| Duration::from_millis(age) < stale)
    }
}

pub(super) struct PeerWatch {
    revision: Watch,
    status: Option<Status>,
    reachable: bool,
}

impl PeerWatch {
    pub fn refresh(&mut self, dirs: &Dirs, peer: &Peer, now: SystemTime, stale: Duration) -> bool {
        let mut changed = false;
        if self.revision.changed().unwrap_or(false)
            && let Ok(status) = dirs.peer_status(peer)
        {
            fn jobs(status: &Option<Status>) -> &[Summary] {
                status.as_ref().map_or(&[], |status| &status.jobs)
            }
            changed = jobs(&self.status) != jobs(&status);
            self.status = status;
        }
        let reachable = self
            .status
            .as_ref()
            .is_some_and(|status| status.reachable(now, stale));
        changed | (std::mem::replace(&mut self.reachable, reachable) != reachable)
    }
}

pub(super) fn label_valid(label: &str) -> Result<()> {
    ensure!(
        !label.trim().is_empty() && label.len() <= 96 && !label.chars().any(char::is_control),
        "invalid link label (use 1–96 bytes without control characters)"
    );
    Ok(())
}

fn command_valid(command: &[String]) -> Result<()> {
    ensure!(
        command.first().is_some_and(|program| !program.is_empty())
            && !command.iter().any(|arg| arg.contains('\0')),
        "invalid link command argv"
    );
    Ok(())
}

fn millis(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(super) fn hash(code: &str) -> String {
    format!("{:x}", Sha256::digest(code.as_bytes()))
}

pub(super) fn secret_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0;
    for (a, b) in a.bytes().zip(b.bytes()) {
        difference |= std::hint::black_box(a ^ b);
    }
    difference == 0
}

pub(super) fn random_hex<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    File::open("/dev/urandom")?
        .read_exact(&mut bytes)
        .context("reading system randomness")?;
    let mut hex = String::with_capacity(N * 2);
    for byte in bytes {
        write!(hex, "{byte:02x}").unwrap();
    }
    Ok(hex)
}

pub(super) fn open_lock(path: &Path) -> Result<File> {
    fs::create_dir_all(path.parent().unwrap())?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

pub(super) fn try_lock(file: &File, mode: libc::c_int) -> Result<bool> {
    match flock(file, mode | libc::LOCK_NB) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error).context("locking link file"),
    }
}

pub(super) fn flock(file: &File, mode: libc::c_int) -> io::Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), mode) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

// Link files are replaced atomically. Idle links needn't parse them on each poll.
pub(super) struct ConfigWatch {
    profile: Watch,
    access: Watch,
}

impl ConfigWatch {
    pub(super) fn changed(&mut self) -> Result<bool> {
        let profile = self.profile.changed()?;
        let access = self.access.changed()?;
        Ok(profile || access)
    }
}

pub(super) struct Watch {
    path: PathBuf,
    revision: Option<Revision>,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Revision {
    Missing,
    Present {
        device: u64,
        inode: u64,
        modified: SystemTime,
    },
}

impl Watch {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            revision: None,
        }
    }

    pub(super) fn changed(&mut self) -> Result<bool> {
        let revision = match fs::metadata(&self.path) {
            Ok(meta) => Revision::Present {
                device: meta.dev(),
                inode: meta.ino(),
                modified: meta.modified()?,
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Revision::Missing,
            Err(error) => {
                return Err(error).with_context(|| format!("checking {}", self.path.display()));
            }
        };
        Ok(self.revision.replace(revision) != Some(revision))
    }
}

pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
    };
    // Serde's error can quote file contents, including keys. Report only which file failed.
    serde_json::from_reader(io::BufReader::new(file))
        .map(Some)
        .map_err(|_| anyhow::anyhow!("invalid JSON in {}", path.display()))
}

pub(super) fn write_json(path: &Path, value: &impl Serialize, durable: bool) -> Result<()> {
    fn replace(path: &Path, value: &impl Serialize, durable: bool) -> Result<()> {
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        let mut bytes = serde_json::to_vec(value)?;
        bytes.push(b'\n');
        file.write_all(&bytes)?;
        if durable {
            file.as_file().sync_all()?;
        }
        file.persist(path)?;
        if durable {
            File::open(dir)?.sync_all()?;
        }
        Ok(())
    }
    replace(path, value, durable).with_context(|| format!("replacing {}", path.display()))
}
