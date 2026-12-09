use super::*;
use serde_json::json;
use std::process::Command;

const CHAT: &str = "0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e11";
const PROJECT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn project_key() -> ProjectKey {
    PROJECT.to_owned().try_into().unwrap()
}

struct Site {
    dirs: Dirs,
    api: Requests,
    id: DeviceId,
    checkout: PathBuf,
}

impl Site {
    fn new(root: &Path, name: &str, work: bool) -> Self {
        let root = root.join(name);
        let dirs = Dirs::new(&root.join("config"), &root.join("state"));
        dirs.init(work, || Ok(name.to_owned())).unwrap();
        let id = configured(&dirs).unwrap().device;
        let checkout = root.join("repo");
        fs::create_dir_all(&checkout).unwrap();
        for args in [
            &["init", "--quiet"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=fixture@localhost",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        ] {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&checkout)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let api = Requests { dirs: dirs.clone() };
        let site = Self {
            dirs,
            id,
            api,
            checkout,
        };
        if !work {
            site.link_project(false);
        }
        site
    }

    fn link_project(&self, work: bool) {
        self.dirs
            .link_classified_project(
                super::super::projects::Project {
                    key: project_key(),
                    path: self.checkout.to_str().unwrap().into(),
                },
                work,
            )
            .unwrap();
    }

    fn pair(&self, other: &Site) -> Peer {
        let config = configured(&other.dirs).unwrap();
        let peer = Peer {
            device: config.device.clone(),
            label: config.device.to_string(),
            work: config.work,
            work_trusted: false,
            key: "f".repeat(64),
            command: None,
        };
        self.dirs
            .finish_pair(peer.clone(), SystemTime::now())
            .unwrap();
        peer
    }

    fn trust(&self, peer: &Peer) -> Peer {
        self.dirs.trust_work(&peer.label, true).unwrap();
        configured(&self.dirs)
            .unwrap()
            .peers
            .into_iter()
            .find(|current| current.device == peer.device)
            .unwrap()
    }

    fn grant(&self, job: &JobId, peer: &Peer) -> Grant {
        self.try_grant(job, peer, &project_key()).unwrap()
    }

    fn try_grant(&self, job: &JobId, peer: &Peer, project: &ProjectKey) -> Result<Grant> {
        prepare(
            &self.dirs,
            &configured(&self.dirs).unwrap(),
            peer,
            Moving {
                job,
                interrupted: false,
                label: Some("release review"),
            },
            project,
            &SnapshotId::random().unwrap(),
            "claude",
        )
    }

    fn stage(&self, grant: &Grant, peer: &Peer, transcript: &[u8]) -> Result<()> {
        let project: ProjectKey = PROJECT.to_owned().try_into()?;
        let receipt = landing_path(&self.dirs, peer, &grant.checkpoint);
        let git = |args: &[&str]| -> Result<String> {
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.checkout)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@localhost",
                ])
                .args(args)
                .output()?;
            ensure!(output.status.success(), "fixture Git operation failed");
            Ok(String::from_utf8(output.stdout)?.trim_end().into())
        };
        let head = git(&["rev-parse", "HEAD"])?;
        let tree = git(&["rev-parse", "HEAD^{tree}"])?;
        let commit = git(&["commit-tree", &tree, "-p", &head, "-m", "fixture"])?;
        // A repeated request addresses the same immutable checkout even if time advanced.
        if !receipt.try_exists()? {
            write_json(
                &receipt,
                &json!({"project": PROJECT, "commit":commit, "outcome": {"type":"landed", "path": self.checkout, "branch":"main"}}),
                true,
            )?;
        }
        let meta = json!({
            "version":1, "kind":"claude", "id":CHAT, "cwd":["/source/repo"], "store":null,
            "files":[format!("{CHAT}.jsonl")]
        });
        let mut files = vec![
            ("meta.json".to_owned(), serde_json::to_vec(&meta)?),
            ("0".into(), transcript.to_vec()),
        ];
        seal(&mut files, grant)?;
        stage(
            &self.dirs,
            peer,
            &grant.checkpoint,
            &project,
            &self.checkout,
            files,
        )
    }

    fn release(&self, grant: &Grant, peer: &Peer) -> Result<RequestId> {
        let landed = Landed {
            path: String::new(),
            checkpoint: Some(grant.checkpoint.clone()),
            writer_guard: None,
        };
        self.api
            .release(&grant.job, &peer.device, &landed, &grant.program)
    }
}

/// Each native Claude unpacker writes only to a test process's disposable home.
fn isolated_home(test: &str) -> Option<PathBuf> {
    const ROOT: &str = "CRIT_HANDOFF_FIXTURE";
    if let Some(root) = std::env::var_os(ROOT) {
        return Some(root.into());
    }
    let temp = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{}::{test}", module_path!().split_once("::").unwrap().1),
            "--nocapture",
        ])
        .env(ROOT, temp.path())
        .env("HOME", temp.path())
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    None
}

#[test]
fn only_the_released_and_acknowledged_checkpoint_can_start_after_restart() {
    let Some(root) =
        isolated_home("only_the_released_and_acknowledged_checkpoint_can_start_after_restart")
    else {
        return;
    };
    let a = Site::new(&root, "a", false);
    let b = Site::new(&root, "b", false);
    let peer_b = a.pair(&b);
    let peer_a = b.pair(&a);
    let job = JobId::random().unwrap();
    assert!(
        prepare(
            &a.dirs,
            &configured(&a.dirs).unwrap(),
            &peer_b,
            Moving {
                job: &job,
                interrupted: false,
                label: None
            },
            &project_key(),
            &SnapshotId::random().unwrap(),
            "claude",
        )
        .is_err()
    );
    negotiated(&a.dirs, &peer_b, true).unwrap();
    negotiated(&b.dirs, &peer_a, true).unwrap();
    let mut first = a.grant(&job, &peer_b);
    let legacy = serde_json::to_value(&first).unwrap();
    assert!(legacy.get("work").is_none());
    assert_eq!(serde_json::from_value::<Grant>(legacy).unwrap(), first);
    first.interrupted = true;
    assert_eq!(receive_release(&b.dirs, &peer_a, &first).unwrap(), None);
    assert!(a.release(&first, &peer_b).is_err());
    b.stage(&first, &peer_a, b"first checkpoint").unwrap();
    b.stage(&first, &peer_a, b"first checkpoint").unwrap();
    assert!(b.stage(&first, &peer_a, b"conflicting bytes").is_err());
    assert!(b.api.pending_handoffs().unwrap().is_empty());
    assert!(b.api.claim(&job).unwrap().is_none());
    assert!(a.api.can_restore(&job).unwrap());

    // Two sends race. Both are staged but only one can become the current owner's successor.
    let competing = a.grant(&job, &peer_b);
    b.stage(&competing, &peer_a, b"another checkpoint").unwrap();
    acknowledged(&a.dirs, &peer_b, &competing, &project_key()).unwrap();
    acknowledged(&a.dirs, &peer_b, &first, &project_key()).unwrap();
    assert_eq!(a.release(&first, &peer_b).unwrap(), first.request);
    assert_eq!(a.release(&first, &peer_b).unwrap(), first.request);
    assert!(a.release(&competing, &peer_b).is_err());
    let stale = super::super::Summary {
        id: job.clone(),
        state: super::super::JobState::Idle,
        work: false,
        description: None,
    };
    a.dirs
        .register(true)
        .unwrap()
        .write(std::slice::from_ref(&stale))
        .unwrap();
    assert!(a.dirs.outgoing(false, false).unwrap().is_empty());
    let waiting = a
        .dirs
        .view(
            &configured(&a.dirs).unwrap(),
            SystemTime::now(),
            Timing::DEFAULT.stale,
        )
        .unwrap();
    assert_eq!(waiting[0].jobs[0].id, job);
    assert_eq!(waiting[0].jobs[0].state, super::super::JobState::Waiting);
    let reopened = Requests::new(&a.dirs.config, &a.dirs.state);
    assert!(!reopened.can_restore(&job).unwrap());
    assert_eq!(releases(&a.dirs, &peer_b).unwrap(), [first.clone()]);
    assert!(b.api.pending_handoffs().unwrap().is_empty());

    // Loss of either the release or the acknowledgment simply repeats the same message.
    for _ in 0..2 {
        assert_eq!(
            receive_release(&b.dirs, &peer_a, &first).unwrap(),
            Some(false)
        );
    }
    assert!(
        !staging_path(&b.dirs, &a.id, &competing.checkpoint)
            .with_extension("chat")
            .exists()
    );
    assert_eq!(
        b.api.pending_handoffs().unwrap(),
        std::slice::from_ref(&job)
    );
    assert!(!b.api.can_restore(&job).unwrap());
    fs::write(b.checkout.join("local.txt"), "new work after landing").unwrap();
    let claim = b.api.claim(&job).unwrap().unwrap();
    assert_ne!(claim.handoff.path, b.checkout);
    assert!(!claim.handoff.path.join("local.txt").exists());
    assert_eq!(
        fs::read_to_string(b.checkout.join("local.txt")).unwrap(),
        "new work after landing"
    );
    assert_eq!(claim.handoff.resume, CHAT);
    assert_eq!(claim.handoff.label.as_deref(), Some("release review"));
    assert_eq!(claim.handoff.job, job);
    assert!(b.api.claim(&job).unwrap().is_none());
    assert!(b.api.take_continuation(&claim).unwrap());
    assert!(!b.api.take_continuation(&claim).unwrap());
    drop(claim); // The elected window died before checkpointing its workspace.
    let replay = Requests::new(&b.dirs.config, &b.dirs.state)
        .claim(&job)
        .unwrap()
        .unwrap();
    assert!(!b.api.take_continuation(&replay).unwrap());
    let package = staging_path(&b.dirs, &a.id, &first.checkpoint).with_extension("chat");
    assert!(package.exists());
    b.api.installed(&replay).unwrap();
    assert!(!package.exists());
    assert!(b.api.can_restore(&job).unwrap());
    assert!(b.api.pending_handoffs().unwrap().is_empty());
    assert_eq!(
        receive_release(&b.dirs, &peer_a, &first).unwrap(),
        Some(true)
    );
    b.stage(&first, &peer_a, b"first checkpoint").unwrap();
    assert!(!package.exists(), "a replay recreated the retired package");
    receive_receipt(
        &a.dirs,
        &peer_b,
        &job,
        &competing.request,
        true,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(releases(&a.dirs, &peer_b).unwrap().len(), 1);
    receive_receipt(
        &a.dirs,
        &peer_b,
        &job,
        &first.request,
        true,
        SystemTime::now(),
    )
    .unwrap();
    assert!(releases(&a.dirs, &peer_b).unwrap().is_empty());
    drop(replay);

    let back = b.grant(&job, &peer_a);
    assert_eq!(back.previous.as_ref(), Some(&first.request));
    a.stage(&back, &peer_b, b"second turn").unwrap();
    acknowledged(&b.dirs, &peer_a, &back, &project_key()).unwrap();
    b.release(&back, &peer_a).unwrap();
    assert_eq!(
        receive_release(&a.dirs, &peer_b, &back).unwrap(),
        Some(false)
    );
    assert_eq!(
        receive_release(&b.dirs, &peer_a, &first).unwrap(),
        Some(true)
    );
    assert_eq!(receive_release(&b.dirs, &peer_a, &competing).unwrap(), None);
    assert!(b.api.claim(&job).unwrap().is_none());
    assert!(!b.api.can_restore(&job).unwrap());
    let returned = a.api.claim(&job).unwrap().unwrap();
    a.api.installed(&returned).unwrap();
    assert!(a.release(&first, &peer_b).is_err());
    assert!(a.release(&competing, &peer_b).is_err());
    assert!(a.api.can_restore(&job).unwrap());
}

#[test]
fn a_work_pairing_cannot_stage_or_grant_a_chat_or_reuse_a_personal_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let work = Site::new(root.path(), "work", true);
    let mac = Site::new(root.path(), "mac", false);
    let personal = work.pair(&mac);
    let work_peer = mac.pair(&work);
    let job = JobId::random().unwrap();
    let grant = Grant {
        job: job.clone(),
        request: RequestId::random().unwrap(),
        checkpoint: SnapshotId::random().unwrap(),
        source: work.id.clone(),
        target: mac.id.clone(),
        generation: 1,
        previous: None,
        prior: Vec::new(),
        program: "claude".into(),
        work: true,
        interrupted: false,
        label: None,
    };
    assert!(
        prepare(
            &work.dirs,
            &configured(&work.dirs).unwrap(),
            &personal,
            Moving {
                job: &job,
                interrupted: false,
                label: None
            },
            &project_key(),
            &grant.checkpoint,
            "claude",
        )
        .is_err()
    );
    assert!(mac.stage(&grant, &work_peer, b"work fixture").is_err());
    assert!(
        receive_release(&mac.dirs, &work_peer, &grant)
            .unwrap()
            .is_none()
    );
    assert!(mac.api.pending_handoffs().unwrap().is_empty());
    assert!(!mac.dirs.root.join("checkpoints").exists());
}

#[test]
fn trusted_work_handoffs_return_to_workbox_and_cannot_continue_to_personal_linux() {
    let Some(root) = isolated_home(
        "trusted_work_handoffs_return_to_workbox_and_cannot_continue_to_personal_linux",
    ) else {
        return;
    };
    let workbox = Site::new(&root, "workbox", true);
    let air = Site::new(&root, "air", false);
    let linux = Site::new(&root, "linux", false);
    let to_air = workbox.trust(&workbox.pair(&air));
    let to_workbox = air.trust(&air.pair(&workbox));
    let to_linux = air.pair(&linux);
    let linux_to_air = linux.pair(&air);
    workbox.link_project(false);
    air.link_project(true);
    for (site, peer) in [(&workbox, &to_air), (&air, &to_workbox), (&air, &to_linux)] {
        negotiated(&site.dirs, peer, true).unwrap();
    }
    let job = JobId::random().unwrap();
    let first = workbox.grant(&job, &to_air);
    assert!(first.work);
    let mut downgraded = first.clone();
    downgraded.work = false;
    assert!(air.stage(&downgraded, &to_workbox, b"work turn").is_err());
    air.stage(&first, &to_workbox, b"work turn").unwrap();
    acknowledged(&workbox.dirs, &to_air, &first, &project_key()).unwrap();
    workbox.release(&first, &to_air).unwrap();
    assert_eq!(
        releases(&workbox.dirs, &to_air).unwrap(),
        std::slice::from_ref(&first)
    );
    let view = workbox
        .dirs
        .view(
            &configured(&workbox.dirs).unwrap(),
            SystemTime::now(),
            Timing::DEFAULT.stale,
        )
        .unwrap();
    assert!(view[0].jobs[0].work);
    assert_eq!(
        receive_release(&air.dirs, &to_workbox, &first).unwrap(),
        Some(false)
    );
    air.dirs.trust_work(&to_workbox.label, false).unwrap();
    assert!(air.api.claim(&job).is_err());
    let to_workbox = air.trust(&to_workbox);
    negotiated(&air.dirs, &to_workbox, true).unwrap();
    let claim = air.api.claim(&job).unwrap().unwrap();
    assert!(claim.handoff.work);
    assert_eq!(claim.handoff.job, job);
    air.api.installed(&claim).unwrap();
    drop(claim);
    let receipt = receive_release(&air.dirs, &to_workbox, &first).unwrap();
    assert_eq!(receipt, Some(true));
    receive_receipt(
        &workbox.dirs,
        &to_air,
        &job,
        &first.request,
        true,
        SystemTime::now(),
    )
    .unwrap();
    assert!(releases(&workbox.dirs, &to_air).unwrap().is_empty());
    assert!(is_work_job(&air.dirs, &job).unwrap());

    // A restored old pane might still publish a personal row. Stable ownership wins.
    let row = super::super::Summary {
        id: job.clone(),
        state: super::super::JobState::Running,
        work: false,
        description: None,
    };
    air.dirs.register(true).unwrap().write(&[row]).unwrap();
    assert!(air.dirs.outgoing(false, false).unwrap()[0].work);
    let personal_project = ProjectKey::try_from("b".repeat(40)).unwrap();
    assert!(air.try_grant(&job, &to_linux, &project_key()).is_err());
    assert!(air.try_grant(&job, &to_linux, &personal_project).is_err());
    assert!(air.api.can_handoff(&job, &linux.id).is_err());
    // An ordinary personal receiver checks work provenance even if its sender submits bytes.
    let mut misdirected = first.clone();
    misdirected.source = air.id.clone();
    misdirected.target = linux.id.clone();
    assert!(
        linux
            .stage(&misdirected, &linux_to_air, b"work turn")
            .is_err()
    );
    assert_eq!(
        receive_release(&linux.dirs, &linux_to_air, &misdirected).unwrap(),
        None
    );
    assert!(!linux.dirs.root.join("checkpoints").exists());

    let back = air.grant(&job, &to_workbox);
    assert!(back.work);
    assert_eq!(back.previous.as_ref(), Some(&first.request));
    let mut downgraded = back.clone();
    downgraded.work = false;
    assert!(!downgraded.valid_proof());
    assert!(!can_receive(&workbox.dirs, &downgraded).unwrap());
    workbox.stage(&back, &to_air, b"return turn").unwrap();
    acknowledged(&air.dirs, &to_workbox, &back, &project_key()).unwrap();
    air.release(&back, &to_workbox).unwrap();
    assert_eq!(
        receive_release(&workbox.dirs, &to_air, &back).unwrap(),
        Some(false)
    );
    let returned = workbox.api.claim(&job).unwrap().unwrap();
    assert!(returned.handoff.work);
    assert_eq!(returned.handoff.job, job);
    assert_eq!(returned.handoff.resume, CHAT);
    workbox.api.installed(&returned).unwrap();
    assert!(!air.api.can_restore(&job).unwrap());
    assert!(workbox.api.can_restore(&job).unwrap());
}

#[test]
fn a_native_work_chat_remains_protected_after_its_checkout_and_window_are_gone() {
    let root = tempfile::tempdir().unwrap();
    let air = Site::new(root.path(), "air", false);
    let linux = Site::new(root.path(), "linux", false);
    let peer = air.pair(&linux);
    negotiated(&air.dirs, &peer, true).unwrap();
    let job = JobId::random().unwrap();
    air.dirs
        .classify_jobs(&mut [super::super::Summary {
            id: job.clone(),
            state: super::super::JobState::Stopped,
            work: true,
            description: None,
        }])
        .unwrap();
    assert!(air.dirs.outgoing(false, true).unwrap().is_empty());
    assert!(is_work_job(&air.dirs, &job).unwrap());
    assert!(air.try_grant(&job, &peer, &project_key()).is_err());
    assert!(
        air.try_grant(&JobId::random().unwrap(), &peer, &project_key())
            .is_ok()
    );
}

#[test]
fn reclassification_fences_a_pending_personal_release_without_creating_another_owner() {
    let root = tempfile::tempdir().unwrap();
    let air = Site::new(root.path(), "air", false);
    let linux = Site::new(root.path(), "linux", false);
    let peer = air.pair(&linux);
    negotiated(&air.dirs, &peer, true).unwrap();
    let paused = air.grant(&JobId::random().unwrap(), &peer);
    let released = air.grant(&JobId::random().unwrap(), &peer);
    let native = air.grant(&JobId::random().unwrap(), &peer);
    for grant in [&paused, &released, &native] {
        acknowledged(&air.dirs, &peer, grant, &project_key()).unwrap();
    }
    let ack: serde_json::Value = read_json(&sent_path(&air.dirs, &paused.checkpoint))
        .unwrap()
        .unwrap();
    assert_eq!(ack.as_object().unwrap().len(), 2);
    air.release(&released, &peer).unwrap();
    air.release(&native, &peer).unwrap();
    assert_eq!(releases(&air.dirs, &peer).unwrap().len(), 2);
    air.dirs
        .classify_jobs(&mut [super::super::Summary {
            id: native.job.clone(),
            state: super::super::JobState::Stopped,
            work: true,
            description: None,
        }])
        .unwrap();
    assert_eq!(
        releases(&air.dirs, &peer).unwrap(),
        std::slice::from_ref(&released)
    );
    air.link_project(true);
    assert!(releases(&air.dirs, &peer).unwrap().is_empty());
    assert!(air.release(&paused, &peer).is_err());
    assert!(air.api.can_restore(&paused.job).unwrap());
    assert!(!air.api.can_restore(&released.job).unwrap());
    let view = air
        .dirs
        .view(
            &configured(&air.dirs).unwrap(),
            SystemTime::now(),
            Timing::DEFAULT.stale,
        )
        .unwrap();
    assert!(view[0].jobs.is_empty());
}

#[test]
fn an_ordinary_peer_cannot_transfer_a_work_project_or_use_a_stale_work_offer() {
    use super::super::{
        store::Offer,
        sync::{Accepted, Action, Outcome},
        transport::Stream,
    };
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixStream,
    };

    let root = tempfile::tempdir().unwrap();
    let air = Site::new(root.path(), "air", false);
    let linux = Site::new(root.path(), "linux", false);
    let workbox = Site::new(root.path(), "workbox", true);
    let ordinary = air.pair(&linux);
    let trusted = air.trust(&air.pair(&workbox));
    air.link_project(true);
    let key = project_key();
    let snapshot = SnapshotId::random().unwrap();
    let report = || {
        Action::Report(Outcome::Failed {
            reason: "fixture".into(),
        })
    };
    let reply = |peer: &Peer, action: Action| -> String {
        let (server, client) = UnixStream::pair().unwrap();
        let stream = Stream::new(server.try_clone().unwrap(), server).unwrap();
        sync::accept(
            Accepted {
                dirs: &air.dirs,
                config: configured(&air.dirs).unwrap(),
                peer: peer.clone(),
                snapshot: snapshot.clone(),
                action,
            },
            stream,
            Timing::DEFAULT,
        )
        .unwrap();
        let line = BufReader::new(client).lines().next().unwrap().unwrap();
        serde_json::from_str::<serde_json::Value>(&line).unwrap()["type"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let offer = |peer: &Peer, project: &ProjectKey, path: &Path, work: bool| {
        air.dirs
            .write_offer(
                &peer.device,
                &snapshot,
                &Offer {
                    project: project.clone(),
                    checkout: path.to_str().unwrap().into(),
                    chat: true,
                    work,
                },
            )
            .unwrap();
    };
    // The project was classified after an old personal offer was already on disk.
    offer(&ordinary, &key, &air.checkout, false);
    for action in [
        Action::Fetch(key.clone()),
        Action::Upload(key.clone()),
        Action::Install(key.clone(), air.checkout.to_str().unwrap().into()),
        Action::Chat,
        report(),
    ] {
        assert_eq!(reply(&ordinary, action), "failed");
    }
    assert!(air.dirs.take_result(&snapshot).unwrap().is_none());
    // A marked job also protects its offer when the checkout key is otherwise personal.
    let personal_project = ProjectKey::try_from("b".repeat(40)).unwrap();
    offer(
        &ordinary,
        &personal_project,
        &root.path().join("personal"),
        true,
    );
    for action in [Action::Upload(personal_project), Action::Chat, report()] {
        assert_eq!(reply(&ordinary, action), "failed");
    }
    assert!(air.dirs.take_result(&snapshot).unwrap().is_none());
    // A new Git root commit at the same work path still cannot be sent using the plain CLI.
    let new_key = super::super::projects::identify(&air.checkout).unwrap().key;
    assert_ne!(new_key, key);
    assert!(
        sync::send(
            &air.dirs,
            |peer| peer.device == linux.id,
            &air.checkout,
            None,
            None,
            Timing::DEFAULT
        )
        .is_err()
    );
    offer(&ordinary, &new_key, &air.checkout, false);
    assert_eq!(reply(&ordinary, Action::Upload(new_key)), "failed");
    offer(&trusted, &key, &air.checkout, true);
    assert_eq!(reply(&trusted, report()), "failed");
    negotiated(&air.dirs, &trusted, true).unwrap();
    assert_eq!(reply(&trusted, report()), "ready");
    assert!(air.dirs.take_result(&snapshot).unwrap().is_some());
}

#[test]
fn a_chat_returns_through_three_personal_hosts_with_its_original_id() {
    let Some(root) =
        isolated_home("a_chat_returns_through_three_personal_hosts_with_its_original_id")
    else {
        return;
    };
    let a = Site::new(&root, "a", false);
    let b = Site::new(&root, "b", false);
    let c = Site::new(&root, "c", false);
    let ab = a.pair(&b);
    let ba = b.pair(&a);
    let bc = b.pair(&c);
    let cb = c.pair(&b);
    let ca = c.pair(&a);
    let ac = a.pair(&c);
    for (site, peer) in [(&a, &ab), (&b, &bc), (&c, &ca)] {
        negotiated(&site.dirs, peer, true).unwrap();
    }
    let job = JobId::random().unwrap();
    let transfer =
        |from: &Site, to: &Site, receiving_peer: &Peer, sending_peer: &Peer, grant: &Grant| {
            to.stage(grant, sending_peer, b"three-host chat").unwrap();
            acknowledged(&from.dirs, receiving_peer, grant, &project_key()).unwrap();
            from.release(grant, receiving_peer).unwrap();
            assert_eq!(
                receive_release(&to.dirs, sending_peer, grant).unwrap(),
                Some(false)
            );
            let claim = to.api.claim(&job).unwrap().unwrap();
            assert_eq!(claim.handoff.job, job);
            assert_eq!(claim.handoff.resume, CHAT);
            to.api.installed(&claim).unwrap();
            assert!(!from.api.can_restore(&job).unwrap());
        };
    let first = a.grant(&job, &ab);
    transfer(&a, &b, &ab, &ba, &first);
    let second = b.grant(&job, &bc);
    transfer(&b, &c, &bc, &cb, &second);

    // A lost the installed receipt. B can still acknowledge its exact historical release.
    assert_eq!(receive_release(&b.dirs, &ba, &first).unwrap(), Some(true));
    let now = SystemTime::now();
    receive_receipt(&a.dirs, &ab, &job, &first.request, true, now).unwrap();
    let active = super::super::Summary {
        id: job.clone(),
        state: super::super::JobState::Running,
        work: false,
        description: Some("three-host chat".into()),
    };
    a.dirs
        .receive(&ab, vec![active.clone()], None, now - Timing::DEFAULT.stale)
        .unwrap();
    a.dirs
        .receive(&ac, vec![active.clone()], None, now)
        .unwrap();
    let view = a
        .dirs
        .view(&configured(&a.dirs).unwrap(), now, Timing::DEFAULT.stale)
        .unwrap();
    assert!(
        view.iter()
            .find(|peer| peer.device == b.id)
            .unwrap()
            .jobs
            .is_empty()
    );
    assert_eq!(
        view.iter().find(|peer| peer.device == c.id).unwrap().jobs,
        [active]
    );

    let returned = c.grant(&job, &ca);
    assert_eq!(returned.generation, 3);
    assert!(returned.prior[0].matches(&first) && returned.prior[1].matches(&second));
    let mut missing = returned.clone();
    missing.prior.remove(0);
    let mut forged = returned.clone();
    forged.prior[0].request = RequestId::random().unwrap();
    let mut wrong_target = returned.clone();
    wrong_target.prior[0].target = c.id.clone();
    let mut disconnected = returned.clone();
    disconnected.prior[1].source = DeviceId::try_from("d".repeat(32)).unwrap();
    disconnected.prior[1].generation += 1;
    disconnected.generation += 1;
    assert!(
        disconnected.valid_proof(),
        "the fabricated last leg is structurally valid"
    );
    for denied in [missing, forged, wrong_target, disconnected] {
        assert!(!can_receive(&a.dirs, &denied).unwrap());
        assert!(a.stage(&denied, &ac, b"forged").is_err());
        assert!(receive_release(&a.dirs, &ac, &denied).unwrap().is_none());
    }
    transfer(&c, &a, &ca, &ac, &returned);
    assert!(a.api.can_restore(&job).unwrap());
    assert!(!b.api.can_restore(&job).unwrap() && !c.api.can_restore(&job).unwrap());
    assert!(a.api.pending_handoffs().unwrap().is_empty());
    let fourth = a.grant(&job, &ab);
    transfer(&a, &b, &ab, &ba, &fourth);
    assert!(
        !can_receive(&a.dirs, &returned).unwrap(),
        "stale replay reclaimed this chat"
    );
    assert!(a.api.pending_handoffs().unwrap().is_empty());
}
