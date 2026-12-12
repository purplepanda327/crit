use crate::{event::Event, worktree};
use parking_lot::Mutex;
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, mpsc::SyncSender},
    thread,
};

pub(super) fn scan(base: &Path) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    worktree::projects(base, home.as_deref())
}

/// Git probes during discovery must not hold up an explicit path or a
/// workspace command. Only the most recent picker can still use the result.
#[derive(Default)]
pub(super) struct Searches {
    current: Arc<Mutex<Option<(u64, PathBuf)>>>,
}

impl Searches {
    pub(super) fn submit(
        &self,
        request: u64,
        base: &Path,
        events: &SyncSender<Event>,
        scan: impl Fn(&Path) -> Vec<PathBuf> + Send + 'static,
    ) -> io::Result<()> {
        let mut current = self.current.lock();
        if current.is_none() {
            let latest = self.current.clone();
            let events = events.clone();
            thread::Builder::new()
                .name("project-search".into())
                .spawn(move || {
                    // The caller installs the first request before releasing the lock.
                    let mut root = latest.lock().as_ref().unwrap().1.clone();
                    loop {
                        let projects = scan(&root);
                        let mut current = latest.lock();
                        let (request, base) = current.as_ref().unwrap();
                        if *base != root {
                            root.clone_from(base);
                            continue;
                        }
                        let request = *request;
                        *current = None;
                        drop(current);
                        let _ = events.send(Event::Projects { request, projects });
                        break;
                    }
                })?;
        }
        *current = Some((request, base.to_owned()));
        Ok(())
    }
}

#[test]
fn a_blocked_search_keeps_only_the_latest_picker_and_reuses_its_scan() {
    use std::{sync::mpsc, time::Duration};

    let searches = Searches::default();
    let (events, results) = mpsc::sync_channel(1);
    let (started, wait) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let timeout = Duration::from_secs(3);
    searches
        .submit(1, Path::new("first"), &events, move |path| {
            started.send(path.to_owned()).unwrap();
            gate.recv_timeout(timeout).unwrap();
            vec![path.join("found")]
        })
        .unwrap();
    assert_eq!(wait.recv_timeout(timeout).unwrap(), Path::new("first"));
    for (request, root) in [(2, "skipped"), (3, "last")] {
        searches
            .submit(request, Path::new(root), &events, scan)
            .unwrap();
    }
    release.send(()).unwrap();
    assert_eq!(wait.recv_timeout(timeout).unwrap(), Path::new("last"));
    searches
        .submit(4, Path::new("last"), &events, scan)
        .unwrap();
    release.send(()).unwrap();
    let Event::Projects { request, projects } = results.recv_timeout(timeout).unwrap() else {
        panic!("missing search result");
    };
    assert_eq!(request, 4);
    assert_eq!(projects, [PathBuf::from("last/found")]);
}
