use super::{
    DeviceId, Summary, WireSummary,
    store::{Dirs, Peer, secret_eq},
    transport::{DialChild, Frame, MAX_LINE, Stop, Stream, stopped},
    valid_hex,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    os::fd::AsRawFd,
    time::{Duration, Instant, SystemTime},
};

const VERSION: u64 = 1;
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
    },
    Paired {
        device: DeviceId,
        work: bool,
        key: String,
    },
    Jobs {
        jobs: Vec<WireSummary>,
    },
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
    },
    Paired {
        device: &'a DeviceId,
        work: bool,
        key: &'a str,
    },
    Jobs {
        jobs: &'a [Summary],
    },
}

pub(super) fn validate_jobs(jobs: &mut [Summary], work: bool) -> Result<()> {
    ensure!(jobs.len() <= MAX_JOBS, "too many linked jobs");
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
    let mut bytes = serde_json::to_vec(&message)?;
    ensure!(bytes.len() <= MAX_LINE, "link message exceeds 64 KiB");
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn jobs_frame(jobs: &[Summary]) -> Result<Vec<u8>> {
    encode(Outgoing::Jobs { jobs })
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
            key,
            command: Some(command),
        },
        now(),
    )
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
    let response = dirs.zip(request).and_then(|(dirs, request)| match request {
        Incoming::Hello {
            version: VERSION,
            device,
            key,
        } => {
            let mut config = dirs.config().ok()??;
            let index = config
                .peers
                .iter()
                .position(|peer| peer.device == device && secret_eq(&peer.key, &key))?;
            let reply = encode(Outgoing::Welcome {
                device: &config.device,
                work: config.work,
            })
            .ok()?;
            Some((
                reply,
                Some(Session::new(
                    dirs,
                    config.peers.swap_remove(index),
                    config.work,
                    timing,
                    &now,
                    None,
                )),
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
            Some((reply, None))
        }
        _ => None,
    });
    let Some((reply, session)) = response else {
        let _ = stream.send(
            b"{\"type\":\"refused\"}\n",
            Instant::now() + timing.handshake,
            None,
        );
        bail!("link refused");
    };
    stream.send(&reply, Instant::now() + timing.handshake, None)?;
    if let Some(mut session) = session {
        stream.watch_config(session.dirs.subscribe_unpair()?);
        session.exchange(&mut stream)?;
    }
    Ok(())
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
        let request = encode(Outgoing::Hello {
            version: VERSION,
            device: &config.device,
            key: &peer.key,
        })?;
        stream.send(&request, deadline, stop)?;
        let response = decode(stream.receive(deadline, stop)?);
        ensure!(
            matches!(response, Some(Incoming::Welcome { device, work }) if device == peer.device && work == peer.work),
            "link refused"
        );
        let mut session = Session::new(dirs, peer.clone(), config.work, timing, now, stop);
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
    timing: Timing,
    now: &'a dyn Fn() -> SystemTime,
    stop: Option<&'a Stop>,
    seen_jobs: bool,
}

impl<'a> Session<'a> {
    fn new(
        dirs: &'a Dirs,
        peer: Peer,
        work: bool,
        timing: Timing,
        now: &'a dyn Fn() -> SystemTime,
        stop: Option<&'a Stop>,
    ) -> Self {
        Self {
            dirs,
            peer,
            work,
            timing,
            now,
            stop,
            seen_jobs: false,
        }
    }

    fn exchange<R: Read + AsRawFd, W: Write + AsRawFd>(
        &mut self,
        stream: &mut Stream<R, W>,
    ) -> Result<()> {
        let mut expiry = Instant::now() + self.timing.stale;
        let mut next_poll = Instant::now();
        let mut heartbeat = next_poll;
        let mut sent = Vec::new();
        let mut sent_jobs = None;
        let mut offset = 0;
        let mut config = self.dirs.watch_config();
        let mut activity = self.dirs.watch_activity();
        let mut publisher_present = false;
        while !stopped(self.stop) && Instant::now() < expiry {
            if Instant::now() >= next_poll {
                if config.changed()?
                    && !self
                        .dirs
                        .config()?
                        .context("link is not initialized")?
                        .peers
                        .contains(&self.peer)
                {
                    return Ok(());
                }
                if offset == sent.len() {
                    let running = self.dirs.publisher_present()?;
                    let changed = if activity.changed()? || running != publisher_present {
                        publisher_present = running;
                        let jobs = self.dirs.outgoing(self.work, running)?;
                        if sent_jobs.as_ref() != Some(&jobs) {
                            sent = jobs_frame(&jobs)?;
                            sent_jobs = Some(jobs);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if changed || Instant::now() >= heartbeat {
                        offset = 0;
                        heartbeat = Instant::now() + self.timing.heartbeat;
                    }
                }
                next_poll = Instant::now() + self.timing.tick;
                if heartbeat > Instant::now() {
                    next_poll = next_poll.min(heartbeat);
                }
            }
            let mut remaining = &sent[offset..];
            let frame = stream.exchange(&mut remaining, next_poll.min(expiry), self.stop)?;
            offset = sent.len() - remaining.len();
            match frame {
                Frame::Line(_) => {
                    if self.dispatch(frame)? {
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
    fn dispatch(&self, frame: Frame<'_>) -> Result<bool> {
        match decode(frame) {
            Some(Incoming::Jobs { jobs }) if jobs.len() <= MAX_JOBS => {
                let mut jobs: Vec<_> = jobs.into_iter().map(Summary::from).collect();
                if validate_jobs(&mut jobs, self.peer.work).is_ok() {
                    self.dirs.receive(&self.peer, jobs, (self.now)())
                } else {
                    Ok(false)
                }
            }
            _ => Ok(false),
        }
    }
}
