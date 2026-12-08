use super::{
    DeviceId, JobState, Published,
    protocol::{self, Timing},
    store::{Dirs, Peer, PeerWatch, Subscription},
    transport::{Stop, wait},
};
use anyhow::{Context, Result};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    fs::File,
    os::unix::net::UnixStream,
    path::Path,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Instant, SystemTime},
};

pub struct Runtime {
    // Drop the monitor (and its dialers) before releasing the publisher lock.
    _monitor: Worker,
    _publisher: File,
    dirs: Dirs,
    work: bool,
    published: Mutex<Vec<Published>>,
}

impl super::Runtime {
    /// None: this environment is not initialized, or another window already publishes.
    pub fn start(
        config_dir: &Path,
        state_dir: &Path,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Option<Self>> {
        Self::with_timing(
            Dirs::new(config_dir, state_dir),
            wake,
            Timing::DEFAULT,
            SystemTime::now,
        )
    }

    pub(super) fn with_timing(
        dirs: Dirs,
        wake: impl Fn() + Send + Sync + 'static,
        timing: Timing,
        now: impl Fn() -> SystemTime + Send + Sync + 'static,
    ) -> Result<Option<Self>> {
        let Some(config) = dirs.config()? else {
            return Ok(None);
        };
        let Some(publisher) = dirs.try_publish_lock()? else {
            return Ok(None);
        };
        let mut jobs = dirs.activity(config.work)?;
        if jobs.iter().any(|job| job.state != JobState::Stopped) {
            // A new window hasn't yet reported which jobs it restored.
            for job in &mut jobs {
                job.state = JobState::Stopped;
            }
            dirs.write_activity(&jobs)?;
        }
        let monitor_dirs = dirs.clone();
        let watch = dirs.subscribe_unpair()?;
        let now = Arc::new(now);
        let monitor = Worker::start("crit-link", move |stop| {
            monitor(&monitor_dirs, &wake, timing, now, stop, watch)
        })?;
        Ok(Some(Self {
            _monitor: monitor,
            _publisher: publisher,
            dirs,
            work: config.work,
            published: Mutex::new(jobs),
        }))
    }

    pub fn work(&self) -> bool {
        self.work
    }

    /// Writes activity.json only when the canonical set changed.
    pub fn publish(&self, jobs: &[Published]) -> Result<()> {
        let mut jobs = jobs.to_vec();
        protocol::validate_jobs(&mut jobs, self.work)?;
        let mut published = self.published.lock();
        if *published != jobs {
            protocol::jobs_frame(&jobs)?;
            self.dirs.write_activity(&jobs)?;
            *published = jobs;
        }
        Ok(())
    }
}

fn monitor(
    dirs: &Dirs,
    wake: &dyn Fn(),
    timing: Timing,
    now: Arc<impl Fn() -> SystemTime + Send + Sync + 'static>,
    stop: &Stop,
    watch: Subscription,
) {
    let mut peers: HashMap<DeviceId, (Peer, PeerWatch, Option<Worker>)> = HashMap::new();
    let mut config_watch = dirs.watch_config();
    while !stop.is_stopped() {
        let mut changed = false;
        if config_watch.changed().unwrap_or(false) {
            let config = dirs.config().ok().flatten();
            let configured = config
                .as_ref()
                .map_or(&[][..], |config| config.peers.as_slice());
            let previous_count = peers.len();
            peers.retain(|_, (peer, _, _)| configured.contains(peer));
            changed = peers.len() != previous_count;
            for peer in configured {
                peers.entry(peer.device.clone()).or_insert_with(|| {
                    changed = true;
                    let worker = peer.command.as_ref().and_then(|_| {
                        let dirs = dirs.clone();
                        let peer = peer.clone();
                        let now = Arc::clone(&now);
                        Worker::start("crit-link-dial", move |stop| {
                            redial(&dirs, &peer, timing, &*now, stop)
                        })
                        .ok()
                    });
                    (peer.clone(), dirs.watch_peer(peer), worker)
                });
            }
        }
        let current_time = now();
        for (peer, cache, _) in peers.values_mut() {
            changed |= cache.refresh(dirs, peer, current_time, timing.stale);
        }
        if changed {
            wake();
        }
        if wait(stop, Some(&watch), Instant::now() + timing.tick).is_err() {
            break;
        }
    }
    for (_, _, worker) in peers.values() {
        if let Some(worker) = worker {
            worker.cancel();
        }
    }
}

fn redial(dirs: &Dirs, peer: &Peer, timing: Timing, now: &dyn Fn() -> SystemTime, stop: &Stop) {
    let mut delay = timing.retry_min;
    while !stop.is_stopped() {
        if protocol::dial(dirs, peer, timing, now, Some(stop)) {
            delay = timing.retry_min;
        }
        if wait(stop, None, Instant::now() + delay).is_err() {
            break;
        }
        delay = (delay * 2).min(timing.retry_max);
    }
}

struct Worker {
    stop: Arc<Stop>,
    writer: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(name: &str, run: impl FnOnce(&Stop) + Send + 'static) -> Result<Self> {
        let (stop, writer) =
            Stop::new().with_context(|| format!("creating {name} cancellation socket"))?;
        let stop = Arc::new(stop);
        let child_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || run(&child_stop))
            .with_context(|| format!("starting {name} thread"))?;
        Ok(Self {
            stop,
            writer,
            thread: Some(thread),
        })
    }

    fn cancel(&self) {
        self.stop.cancel(&self.writer);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
        let _ = self.thread.take().unwrap().join();
    }
}
