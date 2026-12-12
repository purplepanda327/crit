//! Per-project opt-in, separate from the manual handoff protocol. The side
//! with the existing SSH route drives both directions over one new connection.
mod commits;
mod files;
mod round;

use super::{
    DeviceId, ProjectKey, ownership, profile_dirs,
    projects::{self, Project},
    protocol::{Timing, VERSION},
    store::{self, Config, Dirs, Peer, read_json, write_json},
    transport::{DialChild, Frame, MAX_LINE, Stream},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{Read, Write},
    os::unix::process::CommandExt,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

pub(super) const INTERVAL: Duration = Duration::from_secs(20);
const MAX_PROJECTS: usize = 64;

#[derive(Debug, Clone)]
pub(crate) struct Status {
    pub enabled: bool,
    pub available: bool,
    pub detail: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    project: Project,
    git: bool,
    // Replacing a folder or re-pairing a machine never inherits consent.
    directory: (u64, u64),
    peers: Vec<String>,
    generation: String,
}

fn selections(dirs: &Dirs) -> Result<Vec<Selection>> {
    let items: Vec<Selection> = read_json(&dirs.config.join("auto-sync.json"))?.unwrap_or_default();
    ensure!(
        items.len() <= MAX_PROJECTS
            && items.iter().all(|item| item.root().is_absolute()
                && super::valid_hex(&item.generation, 32)
                && item.peers.iter().all(|p| super::valid_hex(p, 64))),
        "Invalid auto-sync settings"
    );
    Ok(items)
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && path.canonicalize()? == path,
        "Project moved"
    );
    Ok((meta.dev(), meta.ino()))
}

fn project(path: &Path) -> Result<(Project, bool)> {
    let path = path.canonicalize()?;
    ensure!(path.is_dir(), "Choose a project folder");
    let home = std::env::var_os("HOME").and_then(|home| Path::new(&home).canonicalize().ok());
    ensure!(
        path.parent().and_then(Path::parent).is_some()
            && !home.as_ref().is_some_and(|home| home.starts_with(&path)),
        "Choose a project below your home folder"
    );
    if path
        .ancestors()
        .any(|p| p.join(".git").symlink_metadata().is_ok())
    {
        let git = projects::identify(&path)?;
        ensure!(
            path == Path::new(&git.path),
            "Use the main checkout for auto-sync"
        );
        return Ok((git, true));
    }
    ensure!(
        !(path.join("HEAD").is_file() && path.join("objects").is_dir())
            && !path
                .file_name()
                .is_none_or(|name| name.as_encoded_bytes().starts_with(b"."))
            && !home
                .as_ref()
                .and_then(|home| path.strip_prefix(home).ok())
                .is_some_and(|p| p
                    .components()
                    .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))),
        "Choose a project outside hidden folders and Git metadata"
    );
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Invalid folder name")?;
    ensure!(
        name.len() <= 128 && !name.chars().any(char::is_control),
        "Invalid folder name"
    );
    // Only explicitly enabled plain folders participate in this namespace.
    let key = store::hash(&format!("crit-plain-v1/{name}")).try_into()?;
    let path = path.to_str().context("Invalid project path")?.to_owned();
    Ok((Project { key, path }, false))
}

fn eligible(config: &Config, peer: &Peer, project: &Project, git: bool) -> bool {
    let path = Path::new(&project.path);
    let overlaps_work = config
        .work_projects
        .iter()
        .any(|entry| path.starts_with(&entry.path) || Path::new(&entry.path).starts_with(path));
    if config.work || peer.work {
        git && peer.work_trusted && config.project_is_work(&project.key)
    } else {
        !overlaps_work && !config.project_is_work(&project.key)
    }
}

impl Selection {
    fn allowed(&self, config: &Config, peer: &Peer) -> bool {
        self.peers.contains(&store::hash(&peer.key))
            && eligible(config, peer, &self.project, self.git)
            && (!self.git || config.projects.contains(&self.project))
    }

    fn root(&self) -> &Path {
        Path::new(&self.project.path)
    }

    fn directory(&self, dirs: &Dirs, peer: &Peer) -> PathBuf {
        dirs.root
            .join("auto-sync")
            .join(peer.device.to_string())
            .join(&self.generation)
    }

    fn check(&self, dirs: &Dirs, peer: &Peer) -> Result<()> {
        let config = dirs.config()?.context("Pairing removed")?;
        ensure!(
            config.peers.contains(peer)
                && self.allowed(&config, peer)
                && selections(dirs)?.contains(self)
                && identity(self.root())? == self.directory,
            "Auto-sync settings or folder changed"
        );
        ownership::check_work_capability(dirs, &config, peer)
    }
}

fn status_in(dirs: &Dirs, path: &Path) -> Result<Status> {
    let unavailable = |detail: &str| Status {
        enabled: false,
        available: false,
        detail: detail.into(),
    };
    let Some(config) = dirs.config()? else {
        return Ok(unavailable("Pair a device first"));
    };
    let path = path.canonicalize()?;
    let items = selections(dirs)?;
    let selected = items.iter().find(|item| item.root() == path);
    if let Some(item) = selected {
        let views = dirs.view(&config, SystemTime::now(), Timing::DEFAULT.stale)?;
        let mut details = Vec::new();
        for peer in config
            .peers
            .iter()
            .filter(|peer| item.allowed(&config, peer))
        {
            let file = item.directory(dirs, peer).join("result");
            let detail = if identity(&path).ok() != Some(item.directory) {
                "Paused · folder replaced".into()
            } else if !views
                .iter()
                .any(|view| view.device == peer.device && view.reachable)
            {
                format!("Waiting for {}", peer.label)
            } else if let Some(result) = read_json::<String>(&file)?
                && file
                    .metadata()?
                    .modified()?
                    .elapsed()
                    .is_ok_and(|age| age < INTERVAL * 3)
            {
                result
            } else {
                format!("Waiting · enable on {} too", peer.label)
            };
            details.push(detail);
        }
        let detail = details
            .into_iter()
            .min_by_key(|d| (!d.starts_with("Paused"), d.starts_with("Waiting")))
            .unwrap_or_else(|| "Paused · pairing or project changed".into());
        return Ok(Status {
            enabled: true,
            available: true,
            detail,
        });
    }
    let git = match project(&path).and_then(|(project, git)| {
        eligible_peers(dirs, &config, &items, &project, git)?;
        Ok(git)
    }) {
        Ok(git) => git,
        Err(error) => return Ok(unavailable(&error.to_string())),
    };
    let detail = if git {
        "Enable on both copies to link and sync".into()
    } else {
        "Match enabled folders by name".into()
    };
    Ok(Status {
        enabled: false,
        available: true,
        detail,
    })
}

pub(crate) fn status(path: &Path) -> Result<Status> {
    status_in(&profile_dirs()?, path)
}

pub(crate) fn set(path: &Path, enabled: bool) -> Result<Status> {
    let dirs = profile_dirs()?;
    configure(&dirs, path, enabled)?;
    status_in(&dirs, path)
}

fn eligible_peers(
    dirs: &Dirs,
    config: &Config,
    items: &[Selection],
    project: &Project,
    git: bool,
) -> Result<Vec<String>> {
    let path = Path::new(&project.path);
    for private in [&dirs.config, &dirs.root] {
        let resolved = private
            .canonicalize()
            .unwrap_or_else(|_| private.to_owned());
        ensure!(
            !path.starts_with(&resolved) && !resolved.starts_with(path),
            "Choose a project outside Crit's profile"
        );
    }
    ensure!(
        !config
            .projects
            .iter()
            .any(|other| other.key == project.key && *other != *project),
        "Use the linked clone of this project"
    );
    ensure!(items.len() < MAX_PROJECTS, "Too many auto-sync projects");
    ensure!(
        !items.iter().any(|other| other.project.key == project.key
            || other.root().starts_with(path)
            || path.starts_with(other.root())),
        "Matching or overlapping folder already enabled"
    );
    let peers: Vec<_> = config
        .peers
        .iter()
        .filter(|peer| eligible(config, peer, project, git))
        .map(|peer| store::hash(&peer.key))
        .collect();
    ensure!(!peers.is_empty(), "No eligible paired device");
    Ok(peers)
}

fn configure(dirs: &Dirs, path: &Path, enabled: bool) -> Result<()> {
    let path = path.canonicalize()?;
    if !enabled {
        forget(dirs, path.to_str().context("Invalid folder path")?)?;
        return Ok(());
    }
    let (project, git) = project(&path)?;
    let directory = identity(&path)?;
    let _lock = dirs.config_lock()?;
    let config = dirs.config()?.context("Pair a device first")?;
    let mut items = selections(dirs)?;
    if let Some(item) = items.iter().find(|item| item.root() == path) {
        ensure!(
            item.project == project && item.directory == directory && item.git == git,
            "Folder replaced. Turn auto-sync off first"
        );
        return Ok(());
    }
    let peers = eligible_peers(dirs, &config, &items, &project, git)?;
    let generation = store::random_hex::<16>()?;
    if git && !config.projects.contains(&project) {
        dirs.link_project_locked(project.clone(), false)?;
    }
    items.push(Selection {
        project,
        git,
        directory,
        peers,
        generation,
    });
    write_json(&dirs.config.join("auto-sync.json"), &items, true)
}

pub(super) fn forget(dirs: &Dirs, path: &str) -> Result<bool> {
    let _lock = dirs.config_lock()?;
    let mut items = selections(dirs)?;
    let plain = items
        .iter()
        .any(|item| item.project.path == path && !item.git);
    if items.iter().any(|item| item.project.path == path) {
        items.retain(|item| item.project.path != path);
        write_json(&dirs.config.join("auto-sync.json"), &items, true)?;
    }
    Ok(plain)
}

pub(super) fn print_status(dirs: &Dirs) -> Result<()> {
    for item in selections(dirs)? {
        let detail = status_in(dirs, item.root())
            .map(|s| s.detail)
            .unwrap_or_else(|_| "Paused · check project folder".into());
        println!("Auto-sync {} · {}", item.project.path, detail);
    }
    Ok(())
}

pub(super) trait Wire {
    fn send<T: Serialize>(&mut self, message: &T) -> Result<()>;
    fn recv<T: DeserializeOwned>(&mut self) -> Result<T>;
    fn send_bytes(&mut self, bytes: &[u8]) -> Result<()>;
    fn recv_bytes(&mut self, limit: usize) -> Result<Vec<u8>>;
}

struct Channel<R, W> {
    stream: Stream<R, W>,
    deadline: Instant,
}

impl<R: Read + AsRawFd, W: Write + AsRawFd> Channel<R, W> {
    fn new(stream: Stream<R, W>) -> Self {
        Self {
            stream,
            deadline: Instant::now() + Duration::from_secs(120),
        }
    }
}

const CHUNK: usize = 32 * 1024;
impl<R: Read + AsRawFd, W: Write + AsRawFd> Wire for Channel<R, W> {
    fn send<T: Serialize>(&mut self, message: &T) -> Result<()> {
        let mut line = serde_json::to_vec(message)?;
        ensure!(line.len() <= MAX_LINE, "Sync message too large");
        line.push(b'\n');
        Ok(self.stream.send(
            &line,
            self.deadline.min(Instant::now() + Duration::from_secs(30)),
            None,
        )?)
    }
    fn recv<T: DeserializeOwned>(&mut self) -> Result<T> {
        let Frame::Line(line) = self.stream.receive(
            self.deadline.min(Instant::now() + Duration::from_secs(30)),
            None,
        )?
        else {
            anyhow::bail!("Connection interrupted")
        };
        serde_json::from_slice(line).map_err(|_| anyhow::anyhow!("Invalid sync response"))
    }
    fn send_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.send(&bytes.len())?;
        for chunk in bytes.chunks(CHUNK) {
            self.send(&STANDARD.encode(chunk))?;
        }
        Ok(())
    }
    fn recv_bytes(&mut self, limit: usize) -> Result<Vec<u8>> {
        let length: usize = self.recv()?;
        ensure!(length <= limit, "Sync transfer too large");
        let mut data = Vec::new();
        while data.len() < length {
            let piece = STANDARD.decode(self.recv::<String>()?)?;
            ensure!(
                piece.len() == CHUNK.min(length - data.len()),
                "Invalid sync chunk"
            );
            data.extend_from_slice(&piece);
        }
        Ok(data)
    }
}

// Only advertise opaque project keys over an already authenticated status
// connection. Older Crit clients ignore the new frame.
pub(super) fn offer(dirs: &Dirs, peer: &Peer) -> Result<Vec<ProjectKey>> {
    let list = selections(dirs)?;
    if list.is_empty() {
        return Ok(vec![]);
    }
    let config = dirs.config()?.context("Pairing removed")?;
    ensure!(config.peers.contains(peer), "Pairing removed");
    ownership::check_work_capability(dirs, &config, peer)?;
    Ok(list
        .into_iter()
        .filter(|item| item.allowed(&config, peer))
        .map(|item| item.project.key)
        .collect())
}

#[derive(Default)]
pub(super) struct Scheduler {
    running: std::sync::Weak<()>,
    next: Option<Instant>,
}

impl Scheduler {
    pub(super) fn start(
        &mut self,
        dirs: &Dirs,
        peer: &Peer,
        keys: Vec<ProjectKey>,
        other_dials: bool,
    ) {
        if keys.is_empty()
            || keys.len() > MAX_PROJECTS
            || peer.command.is_none()
            || self.running.strong_count() != 0
            || self.next.is_some_and(|t| Instant::now() < t)
        {
            return;
        }
        self.next = Some(Instant::now() + INTERVAL / 2);
        let active = std::sync::Arc::new(());
        self.running = std::sync::Arc::downgrade(&active);
        let dirs = dirs.clone();
        let peer = peer.clone();
        let _ = std::thread::Builder::new()
            .name("crit-auto-sync".into())
            .spawn(move || {
                let _active = active;
                let Ok(Some(config)) = dirs.config() else {
                    return;
                };
                if other_dials && config.device > peer.device {
                    return;
                }
                let Ok(local) = offer(&dirs, &peer) else {
                    return;
                };
                let keys: Vec<_> = local.iter().filter(|key| keys.contains(key)).collect();
                if keys.is_empty() {
                    return;
                }
                // A window may close while Git holds its index lock. Give each
                // round its own process group so it can finish independently.
                if let Ok(crit) = crate::platform::running_executable() {
                    let _ = Command::new(crit)
                        .args([crate::CURRENT_BUILD_ARG, "link", "__autosync"])
                        .arg(peer.device.to_string())
                        .args(keys.iter().map(|key| key.to_string()))
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .process_group(0)
                        .status();
                }
            });
    }
}

pub(super) fn dial(dirs: &Dirs, device: &DeviceId, keys: &[ProjectKey]) -> Result<()> {
    let config = dirs.config()?.context("Pairing removed")?;
    let peer = config
        .peers
        .iter()
        .find(|p| p.device == *device)
        .context("Pairing removed")?;
    let command = peer.command.as_deref().context("No sync route")?;
    for item in selections(dirs)? {
        if keys.contains(&item.project.key) && item.allowed(&config, peer) {
            let _ = item.run(dirs, peer, true, || {
                let (child, stream) = DialChild::start(command)?;
                let mut channel = Channel::new(stream);
                channel.send(&serde_json::json!({
                    "type":"autosync", "version":VERSION,
                    "device": config.device, "key": peer.key,
                    "project":item.project.key
                }))?;
                ensure!(channel.recv::<bool>()?, "Peer not ready");
                Ok((Some(child), channel))
            });
        }
    }
    Ok(())
}

pub(super) fn accept<R: Read + AsRawFd, W: Write + AsRawFd>(
    dirs: &Dirs,
    peer: &Peer,
    key: &ProjectKey,
    stream: Stream<R, W>,
) -> Result<()> {
    let item = selections(dirs)?
        .into_iter()
        .find(|i| i.project.key == *key)
        .context("Auto-sync disabled")?;
    item.run(dirs, peer, false, || {
        let mut channel = Channel::new(stream);
        channel.send(&true)?;
        Ok((None, channel))
    })
}

impl Selection {
    fn run<W: Wire>(
        &self,
        dirs: &Dirs,
        peer: &Peer,
        initiator: bool,
        connect: impl FnOnce() -> Result<(Option<DialChild>, W)>,
    ) -> Result<()> {
        self.check(dirs, peer)?;
        // Share the handoff lock, but skip this round rather than queue behind
        // a manual transfer or deadlock with a second route.
        let lock = store::open_lock(
            &dirs
                .root
                .join("project-locks")
                .join(self.project.key.to_string()),
        )?;
        let directory = self.directory(dirs, peer);
        let mut connection = None;
        let result = (|| {
            ensure!(
                project(self.root())? == (self.project.clone(), self.git),
                "Project changed"
            );
            let (_, wire) = connection.insert(connect()?);
            // Establish SSH before taking the lock. A slow or unavailable
            // route must not block a manual checkout handoff.
            ensure!(store::try_lock(&lock, libc::LOCK_EX)?, "Project busy");
            self.check(dirs, peer)?;
            let detail =
                round::exchange(wire, self, &directory, initiator, || self.check(dirs, peer))?;
            if initiator {
                // Dropping DialChild stops the remote transport. Wait for the
                // receiver to persist its common state before closing the pipe.
                ensure!(wire.recv::<bool>()?, "Peer did not finish");
            }
            Ok::<_, anyhow::Error>(detail)
        })();
        let message = match &result {
            Ok(message) => message.clone(),
            Err(error) => format!("Paused · {}", super::printable(&error.to_string(), 100)),
        };
        write_json(&directory.join("result"), &message, false)?;
        if !initiator
            && result.is_ok()
            && let Some((_, wire)) = connection.as_mut()
        {
            wire.send(&true)?;
        }
        result.map(|_| ())
    }
}
