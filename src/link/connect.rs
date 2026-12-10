//! Pair two OS logins over an authenticated SSH shell. This setup command is separate
//! from the link protocol served to paired peers. Its stdout is a private pipe.
use super::{
    DeviceId, Dirs, class, local_host_name,
    store::{Config, Peer, hash, label_valid, secret_eq},
    transport::{DialChild, Frame, Stream, ssh_command},
    valid_hex,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, Read, Write},
    os::fd::{AsFd, AsRawFd},
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Endpoint {
    pub(super) device: DeviceId,
    pub(super) work: bool,
    pub(super) label: String,
    grant: bool,
    nonce: String,
}

impl Endpoint {
    pub(super) fn lookup<'a>(&self, local: &'a Config) -> Result<Option<&'a Peer>> {
        label_valid(&self.label)?;
        ensure!(valid_hex(&self.nonce, 32), "invalid SSH setup challenge");
        ensure!(
            self.device != local.device,
            "this SSH destination is the same Crit profile"
        );
        ensure!(
            self.work == local.work,
            "this {} login reached a {} Crit profile; check the SSH destination",
            class(local.work),
            class(self.work)
        );
        ensure!(
            !self.grant || self.work,
            "work access requires two work profiles"
        );
        ensure!(
            !local
                .peers
                .iter()
                .any(|p| p.label == self.label && p.device != self.device),
            "the label {:?} already belongs to another device; choose a different label",
            self.label
        );
        let existing = local.peers.iter().find(|p| p.device == self.device);
        ensure!(
            existing.is_none_or(|p| p.work == self.work),
            "the peer's profile type changed"
        );
        Ok(existing)
    }
}

pub(super) fn dial(dirs: &Dirs, args: Vec<&str>) -> Result<()> {
    let mut args = args.into_iter();
    let destination = args
        .next()
        .context("usage: crit link connect SSH_DEST [--label NAME] [--as NAME] [--trust-work]")?;
    ensure!(
        !destination.is_empty()
            && !destination.starts_with('-')
            && !destination.contains(char::is_whitespace)
            && !destination.contains(char::is_control),
        "invalid SSH destination"
    );
    let mut label = None;
    let mut name = local_host_name();
    let mut grant = false;
    let mut old_personal = None;
    while let Some(option) = args.next() {
        match option {
            "--as" => name = args.next().context("--as requires a peer label")?,
            "--label" => label = Some(args.next().context("--label requires a peer label")?),
            "--trust-work" => grant = true,
            "--retire-personal" => {
                old_personal = Some(
                    args.next()
                        .context("--retire-personal requires the old personal peer label")?,
                )
            }
            _ => bail!("unknown connect option {option:?}"),
        }
    }
    label_valid(name)?;
    if let Some(label) = label {
        label_valid(label)?;
    }
    if let Some(old) = old_personal {
        label_valid(old)?;
        ensure!(grant, "--retire-personal requires --trust-work");
    }
    let local = identity(dirs, name, grant)?;
    let local_id = local.device.clone();
    let route = ssh_command(destination).map(str::to_owned);
    let (_ssh, mut channel) = DialChild::setup(destination, false)?;
    let peer = exchange(dirs, &mut channel, local, label, Some(&route))
        .with_context(|| format!("connecting to {destination}; check SSH key access and that the destination has the current Crit setup"))?;
    super::protocol::verify_ssh(dirs, &peer, &route, grant)
        .context("the SSH route did not pass verification")?;
    println!(
        "Paired with {} ({}). Open Crit on both devices.",
        peer.label,
        class(peer.work)
    );
    if grant {
        println!("Work access is granted on both profiles.");
    }
    if let Some(label) = old_personal {
        let (_ssh, mut admin) = DialChild::setup(destination, true)?;
        send(
            &mut admin,
            &Retirement {
                host: peer.device,
                replacement: local_id,
                label: label.into(),
            },
        )?;
        ensure!(
            read::<bool, _, _>(&mut admin)?,
            "the prior work grant was not retired"
        );
        println!(
            "The personal peer {label} now has status-only Crit access on {}.",
            peer.label
        );
    }
    Ok(())
}

pub(super) fn receive(dirs: &Dirs) -> Result<()> {
    let local = identity(dirs, local_host_name(), false)?;
    let mut channel = stdio()?;
    exchange(dirs, &mut channel, local, None, None)?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    host: DeviceId,
    replacement: DeviceId,
    label: String,
}

fn stdio() -> Result<Stream<std::fs::File, std::fs::File>> {
    let input = std::fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = std::fs::File::from(io::stdout().as_fd().try_clone_to_owned()?);
    Stream::new(input, output)
}

pub(super) fn retire(dirs: &Dirs) -> Result<()> {
    let mut channel = stdio()?;
    let request: Retirement = read(&mut channel)?;
    dirs.retire_personal(&request.host, &request.replacement, &request.label)?;
    send(&mut channel, &true)
}

fn identity(dirs: &Dirs, label: &str, grant: bool) -> Result<Endpoint> {
    let config = dirs.config()?.context(
        "first run crit setup profile personal or crit setup profile work in this login",
    )?;
    ensure!(
        !grant || config.work,
        "--trust-work requires the work login"
    );
    Ok(Endpoint {
        device: config.device,
        work: config.work,
        label: label.to_owned(),
        grant,
        nonce: super::store::random_hex::<16>()?,
    })
}

fn exchange<R: Read + AsRawFd, W: Write + AsRawFd>(
    dirs: &Dirs,
    channel: &mut Stream<R, W>,
    local: Endpoint,
    label: Option<&str>,
    route: Option<&[String]>,
) -> Result<Peer> {
    send(channel, &local)?;
    let mut remote: Endpoint = read(channel)?;
    if let Some(label) = label {
        remote.label = label.to_owned();
    }
    let config = dirs.config()?.context("profile was removed during setup")?;
    let existing = remote.lookup(&config)?;
    // Challenges are fresh and directional. A saved pairing must authenticate before
    // its dial command can be changed to a different SSH destination.
    let proof_for = |from: &Endpoint, to: &Endpoint, key: &str| {
        hash(&format!(
            "crit-ssh-v1/{}/{}/{}/{key}",
            from.device, to.device, to.nonce
        ))
    };
    let proof = existing.map(|p| proof_for(&local, &remote, &p.key));
    send(channel, &proof)?;
    let other: Option<String> = read(channel)?;
    ensure!(
        other.as_ref().is_none_or(|p| valid_hex(p, 64)),
        "invalid pairing proof"
    );
    if let (Some(peer), Some(theirs)) = (existing, &other) {
        ensure!(
            secret_eq(&proof_for(&remote, &local, &peer.key), theirs),
            "pairing keys disagree; review the existing pairing on both devices"
        );
    }
    if let (Some(peer), Some(route), None) = (existing, route, &other) {
        ensure!(
            peer.command.as_deref() == Some(route),
            "this SSH route did not prove the saved pairing; reconnect using the original SSH destination"
        );
    }
    ensure!(
        route.is_none() || !remote.grant,
        "the SSH destination requested an unsolicited work grant"
    );
    // The recipient must authorize the subsequent serving handshake. The caller
    // commits its requested grant and any replacement route after that handshake.
    let grant = route.is_none() && remote.grant;
    // With a complete pair both sides keep their keys. A single existing record repairs
    // an interrupted setup. Concurrent new connections elect the same key creator.
    let peer = if proof.is_some() && other.is_some() {
        dirs.save_ssh_peer(
            &local.device,
            &remote,
            existing.map(|p| p.key.as_str()),
            route,
            grant,
        )?
    } else if proof.is_some() || (other.is_none() && local.device < remote.device) {
        let peer = dirs.save_ssh_peer(&local.device, &remote, None, route, grant)?;
        send(channel, &peer.key)?;
        peer
    } else {
        let key: String = read(channel)?;
        ensure!(
            valid_hex(&key, 64)
                && other.is_none_or(|p| secret_eq(&p, &proof_for(&remote, &local, &key))),
            "invalid pairing response"
        );
        dirs.save_ssh_peer(&local.device, &remote, Some(&key), route, grant)?
    };
    // Both profiles must finish their durable writes before reporting success.
    send(channel, &true)?;
    ensure!(
        read::<bool, _, _>(channel)?,
        "the peer did not finish setup"
    );
    Ok(peer)
}

fn send<R: Read + AsRawFd, W: Write + AsRawFd>(
    channel: &mut Stream<R, W>,
    value: &impl Serialize,
) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    Ok(channel.send(&line, Instant::now() + Duration::from_secs(30), None)?)
}

fn read<T: DeserializeOwned, R: Read + AsRawFd, W: Write + AsRawFd>(
    channel: &mut Stream<R, W>,
) -> Result<T> {
    match channel.receive(Instant::now() + Duration::from_secs(30), None)? {
        Frame::Line(line) => {
            serde_json::from_slice(line).map_err(|_| anyhow::anyhow!("invalid SSH setup response"))
        }
        Frame::Timeout => bail!("SSH setup timed out"),
        _ => bail!("the SSH setup connection closed before both profiles were ready"),
    }
}
