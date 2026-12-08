mod projects;
mod protocol;
mod runtime;
mod store;
mod sync;
mod transport;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, OsString},
    fmt, io,
    os::fd::AsFd,
    path::Path,
    str::FromStr,
    time::SystemTime,
};

pub use runtime::Runtime;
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

impl SnapshotId {
    fn random() -> Result<Self> {
        Ok(Self(store::random_hex::<16>()?))
    }
}

impl JobId {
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Running,
    Waiting,
    Idle,
    Stopped,
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Stopped => "stopped",
        })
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
    pub reachable: bool,
    pub jobs: Vec<Summary>,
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

#[derive(Debug, PartialEq, Eq)]
struct ProjectView {
    /// This profile's checkout, when the project is linked here.
    path: Option<String>,
    /// Every personal peer's label, with its checkout when it linked the project.
    peers: Vec<(String, Option<String>)>,
}

fn class(work: bool) -> &'static str {
    if work { "work" } else { "personal" }
}

pub fn cli(args: &[OsString]) -> Result<()> {
    fn dirs() -> Result<Dirs> {
        let config = crate::settings::Settings::path()?;
        let config = config.parent().context("settings path has no parent")?;
        Ok(Dirs::new(config, &crate::restore::state_directory()?))
    }

    let mut args = args
        .iter()
        .map(|arg| arg.to_str().context("link arguments must be UTF-8"));
    match args.next().transpose()? {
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
                    ["ssh", "-o", "BatchMode=yes", dest, "crit", "link", "serve"]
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
        Some("send") => {
            const USAGE: &str = "usage: crit link send LABEL [PATH]";
            let label = args.next().transpose()?.context(USAGE)?;
            let path = args.next().transpose()?.unwrap_or(".");
            ensure!(args.len() == 0, USAGE);
            let sent = sync::send(&dirs()?, label, Path::new(path), protocol::Timing::DEFAULT)?;
            println!("{sent}");
            Ok(())
        }
        // Started by a status session when a peer offers a snapshot.
        Some("pull") if args.len() == 3 => {
            let mut next = || args.next().unwrap();
            sync::pull(
                &dirs()?,
                &next()?.parse()?,
                &next()?.to_owned().try_into()?,
                &next()?.parse()?,
                protocol::Timing::DEFAULT,
            )
        }
        Some("project") => {
            let mut remove = false;
            let mut path = None;
            for arg in args {
                match arg? {
                    "--remove" if !remove => remove = true,
                    value if path.is_none() && !value.starts_with('-') => path = Some(value),
                    _ => bail!("usage: crit link project [--remove] [PATH]"),
                }
            }
            let path = std::path::absolute(path.unwrap_or("."))?;
            let dirs = dirs()?;
            if remove {
                // A checkout that was deleted is still unlinked by the path it was linked at.
                let path = match projects::identify(&path) {
                    Ok(project) => project.path,
                    Err(_) => path
                        .into_os_string()
                        .into_string()
                        .ok()
                        .context("a linked project's path must be UTF-8")?,
                };
                dirs.unlink_project(&path)?;
                println!("Unlinked {path}");
            } else {
                let project = projects::identify(&path)?;
                let path = project.path.clone();
                match dirs.link_project(project)? {
                    Some(previous) => println!("Linked {path} (was {previous})"),
                    None => println!("Linked {path}"),
                }
            }
            Ok(())
        }
        _ => bail!("usage: crit link [status|init|invite|pair|unpair|project|serve]"),
    }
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
