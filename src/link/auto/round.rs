//! Both devices decide independently which changes they can safely receive.
//! Transfer only named entries from that round's local manifest. A peer never
//! supplies an absolute path, an overwrite decision, or a deletion command.
use super::{
    Selection, Wire,
    commits::{self, Head},
    files::{self, Stamp},
    read_json, write_json,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

type Index = BTreeMap<String, Stamp>;
const MAX_INDEX: usize = 24 << 20;
const MAX_BYTES: u64 = 256 << 20;

#[derive(Serialize, Deserialize)]
struct Hello {
    generation: String,
    git: Option<Head>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Common {
    generation: String,
    head: Option<Head>,
    files: Index,
}

fn swap<T: Serialize + DeserializeOwned>(
    wire: &mut impl Wire,
    local: &T,
    first: bool,
) -> Result<T> {
    if first {
        wire.send(local)?;
        wire.recv()
    } else {
        let remote = wire.recv()?;
        wire.send(local)?;
        Ok(remote)
    }
}

fn swap_large<T: Serialize + DeserializeOwned>(
    wire: &mut impl Wire,
    local: &T,
    first: bool,
) -> Result<T> {
    let bytes = serde_json::to_vec(local)?;
    ensure!(bytes.len() <= MAX_INDEX, "Too many files");
    let data = if first {
        wire.send_bytes(&bytes)?;
        wire.recv_bytes(MAX_INDEX)?
    } else {
        let received = wire.recv_bytes(MAX_INDEX)?;
        wire.send_bytes(&bytes)?;
        received
    };
    serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("Invalid sync index"))
}

fn same(a: &Stamp, b: &Stamp) -> bool {
    a.hash == b.hash && a.size == b.size && a.executable == b.executable
}

// The last common contents, never a clock, determine the direction. On the
// first pass a pristine Git file also has a known common version (same HEAD).
fn want(here: Option<&Stamp>, there: &Stamp, previous: Option<&Stamp>, git: bool) -> bool {
    match here {
        None => previous.is_none() && !there.clean,
        Some(here) if same(here, there) => false,
        Some(here) => match previous {
            Some(base) => same(here, base),
            None => git && here.clean && !there.clean,
        },
    }
}

fn report(count: usize, first: Option<&str>) -> String {
    match first {
        None => "In sync".into(),
        Some(name) => format!(
            "Paused · {count} conflict{} · {}",
            if count == 1 { "" } else { "s" },
            super::super::printable(name, 64)
        ),
    }
}

pub(super) fn exchange(
    wire: &mut impl Wire,
    item: &Selection,
    dir: &Path,
    first: bool,
    authorize: impl Fn() -> Result<()>,
) -> Result<String> {
    let root = item.root();
    let inspect = || item.git.then(|| commits::inspect(root)).transpose();
    let mut local = Hello {
        generation: item.generation.clone(),
        git: inspect()?,
    };
    let remote = swap(wire, &local, first)?;
    ensure!(
        super::super::valid_hex(&remote.generation, 32),
        "Invalid auto-sync ID"
    );
    if let (Some(here), Some(there)) = (&local.git, &remote.git) {
        commits::reconcile(wire, root, here, there, first, &authorize)?;
        if here.commit != there.commit {
            local.git = inspect()?;
            ensure!(
                swap(wire, &local.git, first)? == local.git,
                "Git checkout changed"
            );
        }
    } else {
        ensure!(local.git == remote.git, "Project types differ");
    }
    let verify = || {
        authorize()?;
        ensure!(inspect()? == local.git, "Checkout changed during sync");
        Ok::<_, anyhow::Error>(())
    };
    let path = dir.join("common");
    // When both Git copies are clean and already on the same commit, avoid
    // opening and hashing every tracked file on every background check.
    if item.git {
        let clean = commits::pristine(root)?;
        if swap(wire, &clean, first)? && clean {
            verify()?;
            if path.try_exists()? {
                std::fs::remove_file(&path)?;
            }
            return Ok("In sync".to_string());
        }
    }
    let base = read_json::<Common>(&path)?
        .filter(|old| old.generation == remote.generation && old.head == local.git);
    let mut common = Common {
        generation: remote.generation,
        head: local.git.clone(),
        files: base
            .as_ref()
            .map(|old| old.files.clone())
            .unwrap_or_default(),
    };
    let here = files::scan(root, item.git)?;
    verify()?;
    let digest = crate::worktree::digest(&serde_json::to_vec(&here)?);
    let message = if swap(wire, &digest, first)? == digest {
        common.files = here;
        "In sync".to_string()
    } else {
        let there = swap_large(wire, &here, first)?;
        ensure!(there.len() <= 16_384, "Too many remote files");
        let mut wanted = BTreeSet::new();
        let mut size = 0;
        for (name, stamp) in &there {
            files::validate(name, stamp)?;
            size += stamp.size;
            ensure!(size <= MAX_BYTES, "Project too large");
            if want(here.get(name), stamp, common.files.get(name), item.git)
                && (here.contains_key(name) || files::absent(root, item.git, name)?)
            {
                wanted.insert(name.clone());
            }
        }
        let sending = swap_large(wire, &wanted, first)?;
        ensure!(
            sending
                .iter()
                .all(|n| here.contains_key(n) && !wanted.contains(n)),
            "Invalid file request"
        );
        for receiving in [first, !first] {
            verify()?;
            if receiving {
                for name in &wanted {
                    let after = &there[name];
                    let bytes = wire.recv_bytes(after.size as usize)?;
                    verify()?;
                    files::install(root, item.git, name, here.get(name), after, &bytes)?;
                }
            } else {
                for name in &sending {
                    authorize()?;
                    let bytes = files::read(root, item.git, name, &here[name])?;
                    wire.send_bytes(&bytes)?;
                }
            }
        }
        verify()?;
        ensure!(swap(wire, &true, first)?, "Peer did not finish");
        let mut conflicts = BTreeSet::new();
        common
            .files
            .retain(|name, _| here.contains_key(name) || there.contains_key(name));
        for name in here.keys().chain(there.keys()) {
            if wanted.contains(name) {
                common.files.insert(name.clone(), there[name].clone());
            } else if sending.contains(name)
                || here
                    .get(name)
                    .zip(there.get(name))
                    .is_some_and(|(a, b)| same(a, b))
            {
                common.files.insert(name.clone(), here[name].clone());
            } else {
                conflicts.insert(name);
            }
        }
        report(conflicts.len(), conflicts.first().map(|name| name.as_str()))
    };
    if base.as_ref() != Some(&common) {
        write_json(&path, &common, true)?;
    }
    Ok(message)
}
