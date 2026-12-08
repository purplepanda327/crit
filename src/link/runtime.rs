use super::{
    DeviceId, JobState, Published,
    protocol::{self, Timing},
    store::{ActivityWatch, Dirs, Peer, PeerWatch, Subscription, WindowActivity},
    transport::{Stop, wait},
};
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Instant, SystemTime},
};

pub struct Runtime {
    _monitor: Worker,
    leader: Arc<AtomicBool>,
    window: WindowActivity,
    inventory: ActivityWatch,
    dirs: Dirs,
    work: bool,
    published: Vec<Published>,
}

impl super::Runtime {
    /// None when this profile hasn't enrolled. Only the saved workspace retains stopped rows.
    pub fn start(
        config_dir: &Path,
        state_dir: &Path,
        saved: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Option<Self>> {
        Self::with_timing(
            Dirs::new(config_dir, state_dir),
            saved,
            wake,
            Timing::DEFAULT,
            SystemTime::now,
        )
    }

    pub(super) fn with_timing(
        dirs: Dirs,
        saved: bool,
        wake: impl Fn() + Send + Sync + 'static,
        timing: Timing,
        now: impl Fn() -> SystemTime + Send + Sync + 'static,
    ) -> Result<Option<Self>> {
        let Some(config) = dirs.config()? else {
            return Ok(None);
        };
        let window = dirs.register(saved)?;
        let mut jobs = if saved {
            dirs.saved_activity()?
        } else {
            Vec::new()
        };
        if jobs.iter().any(|job| job.state != JobState::Stopped) {
            for job in &mut jobs {
                job.state = JobState::Stopped;
            }
            window.write(&jobs)?;
        }
        let monitor_dirs = dirs.clone();
        let watch = dirs.subscribe_unpair()?;
        let now = Arc::new(now);
        // Every window contributes jobs and receives requests for them. Exactly
        // one runs the dialers and accepts starts; any survivor can take over.
        let mut lock = dirs.try_lead()?;
        let leader = Arc::new(AtomicBool::new(lock.is_some()));
        let leading = Arc::clone(&leader);
        let monitor = Worker::start("crit-link", move |stop| {
            while !stop.is_stopped() {
                if let Some(_lock) = lock.take() {
                    leading.store(true, Ordering::Release);
                    monitor(&monitor_dirs, &wake, timing, now, stop, watch);
                    leading.store(false, Ordering::Release);
                    break;
                }
                if wait(stop, Some(&watch), Instant::now() + timing.tick).is_err() {
                    break;
                }
                lock = monitor_dirs.try_lead().ok().flatten();
            }
        })?;
        Ok(Some(Self {
            _monitor: monitor,
            leader,
            window,
            inventory: dirs.watch_activity(),
            dirs,
            work: config.work,
            published: jobs,
        }))
    }

    pub fn work(&self) -> bool {
        self.work
    }

    pub fn accepts_starts(&self) -> bool {
        self.leader.load(Ordering::Acquire)
    }

    pub fn refresh_inventory(&mut self) -> Result<Option<Vec<Published>>> {
        if self.inventory.changed()? {
            Ok(Some(self.dirs.outgoing(self.work, true)?))
        } else {
            Ok(None)
        }
    }

    /// A failed workspace checkpoint releases its lock. Don't keep publishing
    /// on behalf of the next window that restores that workspace.
    pub fn detach_workspace(&mut self) -> Result<()> {
        self.window = self.dirs.register(false)?;
        self.published.clear();
        Ok(())
    }

    /// Writes this window's own activity only when its canonical set changed.
    pub fn publish(&mut self, mut jobs: Vec<Published>) -> Result<()> {
        if self.published == jobs {
            return Ok(());
        }
        protocol::validate_inventory(&mut jobs, self.work)?;
        if self.published != jobs {
            self.window.write(&jobs)?;
            self.published = jobs;
        }
        Ok(())
    }

    pub fn retain_published(&mut self, keep: impl FnMut(&Published) -> bool) -> Result<()> {
        let before = self.published.len();
        self.published.retain(keep);
        if self.published.len() != before {
            self.window.write(&self.published)?;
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
