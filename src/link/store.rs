use super::{DeviceId, JobState, PeerView, Summary, protocol, valid_hex};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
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

#[derive(Deserialize, Serialize, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Peer {
    pub device: DeviceId,
    pub label: String,
    pub work: bool,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub device: DeviceId,
    pub work: bool,
    pub peers: Vec<Peer>,
}

impl Config {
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

#[derive(Clone)]
pub(super) struct Dirs {
    pub config: PathBuf,
    pub state: PathBuf,
}

impl Dirs {
    pub fn new(config: &Path, state: &Path) -> Self {
        Self {
            config: config.to_owned(),
            state: state.to_owned(),
        }
    }

    pub(super) fn watch_config(&self) -> Watch {
        Watch::new(self.config_path())
    }

    pub(super) fn watch_activity(&self) -> Watch {
        Watch::new(self.activity_path())
    }

    fn config_path(&self) -> PathBuf {
        self.config.join("link.json")
    }

    fn publisher_path(&self) -> PathBuf {
        self.state.join("link/publisher.lock")
    }

    pub(super) fn activity_path(&self) -> PathBuf {
        self.state.join("link/activity.json")
    }

    fn invites_path(&self) -> PathBuf {
        self.state.join("link/invites.json")
    }

    fn peer_path(&self, device: &DeviceId) -> PathBuf {
        self.state.join("link/peers").join(format!("{device}.json"))
    }

    pub fn config(&self) -> Result<Option<Config>> {
        let path = self.config_path();
        let config: Option<Config> = read_json(&path)?;
        if let Some(config) = &config {
            config
                .validate()
                .with_context(|| format!("invalid config in {}", path.display()))?;
        }
        Ok(config)
    }

    fn initialized(&self) -> Result<Config> {
        self.config()?.context("run crit link init first")
    }

    fn config_lock(&self) -> Result<File> {
        let lock = self.config.join("link.lock");
        let file = open_lock(&lock)?;
        flock(&file, libc::LOCK_EX).with_context(|| format!("locking {}", lock.display()))?;
        Ok(file)
    }

    pub fn init(&self, work: bool, hostname: impl FnOnce() -> Result<String>) -> Result<()> {
        if !work {
            ensure!(
                hostname()? != "workbox",
                "workbox requires crit link init --work"
            );
        }
        let _lock = self.config_lock()?;
        ensure!(self.config()?.is_none(), "link is already initialized");
        let config = Config {
            device: DeviceId::try_from(random_hex::<16>()?)?,
            work,
            peers: Vec::new(),
        };
        write_json(&self.config_path(), &config, true)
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
        let path = self.peer_path(&peer.device);
        match fs::remove_file(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", path.display()));
            }
        }
        write_json(&self.config_path(), &config, true)?;
        self.notify_unpair();
        Ok(())
    }

    pub fn try_publish_lock(&self) -> Result<Option<File>> {
        let path = self.publisher_path();
        let file = open_lock(&path)?;
        Ok(try_lock(&file, libc::LOCK_EX)?.then_some(file))
    }

    pub fn publisher_present(&self) -> Result<bool> {
        let path = self.publisher_path();
        match File::open(&path) {
            Ok(file) => Ok(!try_lock(&file, libc::LOCK_SH)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| format!("opening {}", path.display())),
        }
    }

    pub fn write_activity(&self, jobs: &[Summary]) -> Result<()> {
        #[derive(Serialize)]
        struct BorrowedActivity<'a> {
            jobs: &'a [Summary],
        }
        write_json(&self.activity_path(), &BorrowedActivity { jobs }, false)
    }

    pub fn activity(&self, work: bool) -> Result<Vec<Summary>> {
        let activity: Option<Activity> = read_json(&self.activity_path())?;
        let mut jobs = activity.map_or_else(Vec::new, |a| a.jobs);
        protocol::validate_jobs(&mut jobs, work)?;
        Ok(jobs)
    }

    pub fn outgoing(&self, work: bool, running: bool) -> Result<Vec<Summary>> {
        let mut jobs = self.activity(work)?;
        if !running {
            for job in &mut jobs {
                job.state = JobState::Stopped;
            }
        }
        Ok(jobs)
    }

    pub fn receive(&self, peer: &Peer, jobs: Vec<Summary>, now: SystemTime) -> Result<bool> {
        let _lock = self.config_lock()?;
        if !self.initialized()?.peers.contains(peer) {
            return Ok(false);
        }
        write_json(
            &self.peer_path(&peer.device),
            &Status {
                received_ms: millis(now),
                jobs,
            },
            false,
        )?;
        Ok(true)
    }

    pub fn view(&self, config: &Config, now: SystemTime, stale: Duration) -> Result<Vec<PeerView>> {
        config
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
                    reachable,
                    jobs,
                })
            })
            .collect()
    }

    fn peer_status(&self, peer: &Peer) -> Result<Option<Status>> {
        let mut status: Option<Status> = read_json(&self.peer_path(&peer.device))?;
        if let Some(status) = &mut status {
            protocol::validate_jobs(&mut status.jobs, peer.work)?;
        }
        Ok(status)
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
        Duration::from_millis(millis(now).saturating_sub(self.received_ms)) < stale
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

fn hash(code: &str) -> String {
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

fn open_lock(path: &Path) -> Result<File> {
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

fn try_lock(file: &File, mode: libc::c_int) -> Result<bool> {
    match flock(file, mode | libc::LOCK_NB) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error).context("locking link file"),
    }
}

fn flock(file: &File, mode: libc::c_int) -> io::Result<()> {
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

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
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

fn write_json(path: &Path, value: &impl Serialize, durable: bool) -> Result<()> {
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
