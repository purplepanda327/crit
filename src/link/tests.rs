use super::{
    protocol::{self, Timing},
    store::{Dirs, Peer},
    transport::Stream,
    *,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::Shutdown,
    os::unix::{fs::MetadataExt, net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, UNIX_EPOCH},
};

const NOW: SystemTime = UNIX_EPOCH;
const CALLER: &str = "11111111111111111111111111111111";
const OTHER: &str = "22222222222222222222222222222222";
const KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const PROJECT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_PROJECT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn dirs() -> (tempfile::TempDir, Dirs) {
    let root = tempfile::tempdir().unwrap();
    let dirs = Dirs::new(&root.path().join("config"), &root.path().join("state"));
    (root, dirs)
}

fn init(dirs: &Dirs, work: bool) {
    dirs.init(work, || Ok("linux".to_owned())).unwrap();
}

fn server(
    dirs: &Dirs,
    timing: Timing,
    now: SystemTime,
) -> (BufReader<UnixStream>, JoinHandle<Result<()>>) {
    let (client, server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let dirs = dirs.clone();
    let thread = thread::spawn(move || {
        let stream = Stream::new(server.try_clone()?, server)?;
        protocol::serve(Some(&dirs), stream, timing, || now)
    });
    (BufReader::new(client), thread)
}

fn send(socket: &mut BufReader<UnixStream>, value: &Value) {
    writeln!(socket.get_mut(), "{value}").unwrap();
}

fn recv(socket: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    socket.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|_| panic!("invalid reply {line:?}"))
}

fn hello(device: &str, key: &str) -> Value {
    json!({"type":"hello", "version":1, "device":device, "key":key})
}

fn pair(device: &str, code: &str) -> Value {
    json!({"type":"pair", "version":1, "device":device, "code":code, "work":true})
}

fn install_peer(dirs: &Dirs, label: &str, device: &str, work: bool, command: Option<Vec<String>>) {
    dirs.finish_pair(
        Peer {
            label: label.to_owned(),
            device: device.parse().unwrap(),
            work,
            work_trusted: false,
            key: KEY.into(),
            command,
        },
        NOW,
    )
    .unwrap();
}

fn refusal(dirs: &Dirs, request: Option<Value>, now: SystemTime) {
    let timing = Timing {
        handshake: Duration::from_millis(30),
        ..Timing::DEFAULT
    };
    let (mut client, server) = server(dirs, timing, now);
    if let Some(request) = &request {
        send(&mut client, request);
    }
    let mut raw = String::new();
    client.read_line(&mut raw).unwrap();
    assert_eq!(raw, "{\"type\":\"refused\"}\n");
    assert_eq!(
        server.join().unwrap().unwrap_err().to_string(),
        "link refused"
    );
}

fn job_json(id: &str, work: bool) -> Value {
    json!({"id":id, "state":"running", "work":work})
}

fn published(id: &str, work: bool) -> Published {
    serde_json::from_value(job_json(id, work)).unwrap()
}

fn peer_view(dirs: &Dirs, now: SystemTime) -> Vec<PeerView> {
    view(&dirs.config, &dirs.state, now).unwrap()
}

fn await_condition(mut condition: impl FnMut() -> bool) {
    let timeout = Instant::now() + Duration::from_secs(2);
    while !condition() {
        assert!(Instant::now() < timeout, "condition didn't become true");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn workbox_enrollment_is_explicit_and_saved_activity_is_canonical() {
    let (_temp, dirs) = dirs();
    assert!(
        Runtime::start(&dirs.config, &dirs.state, true, || {})
            .unwrap()
            .is_none()
    );
    assert!(
        dirs.init(false, || Ok("workbox".into()))
            .unwrap_err()
            .to_string()
            .contains("--work")
    );
    assert!(!dirs.config.exists());
    dirs.init(true, || Ok("workbox".into())).unwrap();
    assert!(dirs.config().unwrap().unwrap().work);
    assert!(dirs.init(true, || Ok("workbox".into())).is_err());
    let mut runtime = Runtime::start(&dirs.config, &dirs.state, true, || {})
        .unwrap()
        .unwrap();

    let first = published(CALLER, true);
    let second = published(OTHER, true);
    runtime
        .publish(vec![first.clone(), second.clone()])
        .unwrap();
    let path = dirs.activity_path();
    let inode = fs::metadata(&path).unwrap().ino();
    runtime.publish(vec![second, first]).unwrap();
    assert!(runtime.publish(vec![published(OTHER, false)]).is_err());
    assert_eq!(
        fs::metadata(path).unwrap().ino(),
        inode,
        "same set replaced activity file"
    );
    drop(runtime);
    assert!(
        Runtime::start(&dirs.config, &dirs.state, true, || {})
            .unwrap()
            .is_some()
    );
}

#[test]
fn reordering_mixed_jobs_skips_classification_but_marking_work_does_not() {
    let (_temp, dirs) = dirs();
    init(&dirs, false);
    let mut runtime = Runtime::start(&dirs.config, &dirs.state, true, || {})
        .unwrap()
        .unwrap();
    let first = published(CALLER, false);
    let second = published(OTHER, false);
    runtime
        .publish(vec![first.clone(), second.clone()])
        .unwrap();
    // An unreadable classification file makes an accidental reread observable.
    let marks = dirs.root.join("work-jobs.json");
    fs::write(&marks, "invalid").unwrap();
    runtime
        .publish(vec![second.clone(), first.clone()])
        .unwrap();
    assert!(runtime.publish(vec![first.clone(), first.clone()]).is_err());
    let work = published(CALLER, true);
    assert!(runtime.publish(vec![second.clone(), work.clone()]).is_err());
    fs::remove_file(marks).unwrap();
    runtime.publish(vec![second.clone(), work.clone()]).unwrap();
    runtime.publish(vec![first, second.clone()]).unwrap();
    assert_eq!(dirs.saved_activity().unwrap(), [work, second]);
}

#[test]
fn windows_share_only_their_profiles_inventory_and_route_requests_to_the_owner() {
    let (temp, dirs) = dirs();
    init(&dirs, false);
    // A command-paired peer records every status on the outbound connection.
    // Only one window should dial it at a time, including after the first quits.
    let log = temp.path().join("outgoing");
    let welcome = json!({"type":"welcome","device":CALLER,"work":false});
    let command = vec![
        "sh".into(),
        "-c".into(),
        r#"read -r hello || exit 1; printf '%s\n' "$1"; while IFS= read -r frame; do printf '%s\n' "$frame" >> "$2"; done"#.into(),
        "link-fixture".into(),
        welcome.to_string(),
        log.to_str().unwrap().into(),
    ];
    install_peer(&dirs, "Mac", CALLER, false, Some(command));
    let received = |jobs: Value| {
        fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .any(|line| {
                serde_json::from_str::<Value>(line).is_ok_and(|frame| frame["jobs"] == jobs)
            })
    };
    dirs.link_project(project(PROJECT, "/linux/crit")).unwrap();
    let timing = Timing {
        tick: Duration::from_millis(5),
        ..Timing::DEFAULT
    };
    let open = |saved| {
        Runtime::with_timing(dirs.clone(), saved, || {}, timing, || NOW)
            .unwrap()
            .unwrap()
    };
    let mut owner = open(true);
    let mut other = open(false);
    let a = published(CALLER, false);
    let b = published(OTHER, false);
    owner.publish(vec![a.clone()]).unwrap();
    other.publish(vec![b.clone()]).unwrap();
    assert_eq!(
        other.refresh_inventory().unwrap().unwrap(),
        [a.clone(), b.clone()]
    );

    // Different XDG_CONFIG_HOMEs can share an XDG_STATE_HOME, even on the same host.
    let work = Dirs::new(&temp.path().join("work-config"), &dirs.state);
    init(&work, true);
    let mut isolated = Runtime::with_timing(work, false, || {}, timing, || NOW)
        .unwrap()
        .unwrap();
    assert!(isolated.refresh_inventory().unwrap().unwrap().is_empty());
    assert!(isolated.accepts_starts());
    let (mut peer, serve) = server(&dirs, timing, SystemTime::now());
    send(&mut peer, &hello(CALLER, KEY));
    assert_eq!(recv(&mut peer)["type"], "welcome");
    assert_eq!(recv_type(&mut peer, "jobs")["jobs"], json!([a, b]));
    await_condition(|| received(json!([a, b])));
    let requests = Requests::new(&dirs.config, &dirs.state);
    let start = RequestId::random().unwrap();
    send(
        &mut peer,
        &json!({"type":"start","request":start,"project":PROJECT,"program":"codex"}),
    );
    for kind in ["move", "view", "close"] {
        let request = RequestId::random().unwrap();
        send(
            &mut peer,
            &json!({"type":kind,"request":request,"job":b.id,"rows":12,"cols":40,"view":start}),
        );
    }
    // Make sure all requests have reached the profile before the wrong
    // window polls first, so the assertion actually exercises spool routing.
    send(&mut peer, &json!({"type":"jobs","jobs":[]}));
    await_condition(|| peer_view(&dirs, SystemTime::now())[0].reachable);
    let starts = requests
        .inbox(owner.accepts_starts(), |id| *id == a.id, |_| false)
        .unwrap();
    assert!(matches!(&starts[..], [Inbound::Start { request, .. }] if *request == start));
    let targeted = requests
        .inbox(other.accepts_starts(), |id| *id == b.id, |_| false)
        .unwrap();
    assert_eq!(targeted.len(), 3);
    assert!(
        targeted
            .iter()
            .any(|note| matches!(note, Inbound::Move { job, .. } if *job == b.id))
    );
    assert!(
        targeted
            .iter()
            .any(|note| matches!(note, Inbound::View { job, .. } if *job == b.id))
    );
    assert!(targeted.iter().any(
        |note| matches!(note, Inbound::Close { job, view, device, .. }
        if *job == b.id && *view == start && device.to_string() == CALLER)
    ));

    drop(owner);
    await_condition(|| other.accepts_starts());
    let mut stopped = a.clone();
    stopped.state = JobState::Stopped;
    assert_eq!(
        other.refresh_inventory().unwrap().unwrap(),
        [stopped.clone(), b.clone()]
    );
    assert_eq!(recv_type(&mut peer, "jobs")["jobs"], json!([stopped, b]));
    await_condition(|| received(json!([stopped, b])));
    let mut reopened = open(true);
    reopened.publish(vec![a.clone()]).unwrap();
    drop(other);
    await_condition(|| reopened.accepts_starts());
    assert_eq!(dirs.outgoing(false, true).unwrap(), [a]);
    peer.get_mut().shutdown(Shutdown::Write).unwrap();
    serve.join().unwrap().unwrap();
}

#[test]
fn crashed_independent_windows_leave_no_stopped_or_running_rows() {
    const CHILD: &str = "CRIT_INVENTORY_CRASH_TEST_DIR";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let mut window = Runtime::start(&root.join("config"), &root.join("state"), false, || {})
            .unwrap()
            .unwrap();
        window.publish(vec![published(OTHER, false)]).unwrap();
        // The parent kills this process after its rows have reached a sibling;
        // EOF lets the fixture exit if the parent fails an assertion first.
        io::stdin().read_line(&mut String::new()).unwrap();
        return;
    }
    let (temp, dirs) = dirs();
    init(&dirs, false);
    let mut survivor = Runtime::start(&dirs.config, &dirs.state, false, || {})
        .unwrap()
        .unwrap();
    let job = published(CALLER, false);
    survivor.publish(vec![job.clone()]).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "link::tests::crashed_independent_windows_leave_no_stopped_or_running_rows",
        ])
        .env(CHILD, temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let both = [job.clone(), published(OTHER, false)];
    await_condition(|| {
        survivor
            .refresh_inventory()
            .unwrap()
            .is_some_and(|jobs| jobs == both)
    });
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(survivor.refresh_inventory().unwrap().unwrap(), [job]);
    drop(survivor);
    assert!(dirs.outgoing(false, false).unwrap().is_empty());
}

#[test]
fn authentication_failures_are_indistinguishable_and_do_not_enroll_callers() {
    let (_tmp, dirs) = dirs();
    refusal(&dirs, Some(hello(CALLER, KEY)), NOW);
    assert!(!dirs.config.exists() && !dirs.state.exists());
    init(&dirs, false);
    refusal(&dirs, None, NOW);
    refusal(&dirs, Some(json!({"type":"jobs", "jobs":[]})), NOW);
    install_peer(&dirs, "Known", CALLER, true, None);
    refusal(&dirs, Some(hello(CALLER, &"f".repeat(64))), NOW);

    let expired = dirs.invite("Expired", NOW).unwrap();
    let later = NOW + Duration::from_secs(600);
    refusal(&dirs, Some(pair(OTHER, &expired)), later);
    let code = dirs.invite("Fresh", later).unwrap();
    let invite_text = fs::read_to_string(dirs.root.join("invites.json")).unwrap();
    assert!(!invite_text.contains(&code));
    assert!(dirs.invite("Fresh", later).is_err());
    let (mut client, serve) = server(&dirs, Timing::DEFAULT, later);
    send(&mut client, &pair(OTHER, &code));
    assert_eq!(recv(&mut client)["type"], "paired");
    serve.join().unwrap().unwrap();
    let distinct_device = "33333333333333333333333333333333";
    refusal(&dirs, Some(pair(distinct_device, &code)), later);
    assert_eq!(dirs.config().unwrap().unwrap().peers.len(), 2);
    assert!(!dirs.root.join("peers").exists());
}

#[test]
fn invalid_status_preserves_allowlisted_rows_and_a_silent_peer_goes_stale() {
    let (_tmp, dirs) = dirs();
    init(&dirs, false);
    install_peer(&dirs, "Workbox", CALLER, true, None);
    let (mut client, server) = server(&dirs, Timing::DEFAULT, NOW);
    send(&mut client, &hello(CALLER, KEY));
    assert_eq!(recv(&mut client)["type"], "welcome");
    assert_eq!(recv(&mut client), json!({"type":"jobs", "jobs":[]}));
    let mut job = job_json(CALLER, true);
    job["private"] = json!("ignore me");
    send(
        &mut client,
        &json!({"type":"jobs", "jobs":[job], "also_private":"ignore me"}),
    );
    await_condition(|| peer_view(&dirs, NOW)[0].reachable);
    let live = peer_view(&dirs, NOW);
    assert_eq!(live[0].row_text(&live[0].jobs[0]), "Workbox · running");
    let stale = peer_view(&dirs, NOW + Timing::DEFAULT.stale);
    assert!(!stale[0].reachable);
    assert_eq!(stale[0].row_text(&stale[0].jobs[0]), "Waiting for Workbox");
    let path = dirs.root.join(format!("peers/{CALLER}.json"));
    let cached = fs::read_to_string(&path).unwrap();
    assert!(!cached.contains("ignore me"));

    let mut invalid = Vec::new();
    for (field, value) in [
        ("id", json!("../wrong")),
        ("state", json!("unknown")),
        ("description", json!("hidden\ncontrol")),
        ("description", json!("é".repeat(97))),
        ("description", Value::Null),
        ("work", json!(false)),
    ] {
        let mut bad = job_json(OTHER, true);
        bad[field] = value;
        invalid.push(json!({"type":"jobs", "jobs":[bad]}));
    }
    invalid.push(json!({"type":"jobs", "jobs":(0..257).map(|i| job_json(&format!("{i:032x}"), true)).collect::<Vec<_>>() }));
    invalid.push(json!({"type":"future-message", "jobs":[]}));
    for message in invalid {
        send(&mut client, &message);
    }
    let mut oversized = serde_json::to_vec(&json!({"type":"jobs", "jobs":[]})).unwrap();
    oversized.resize(65_537, b' ');
    oversized.push(b'\n');
    client.get_mut().write_all(&oversized).unwrap();
    client.get_mut().shutdown(Shutdown::Write).unwrap();
    server.join().unwrap().unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), cached);
    assert_eq!(peer_view(&dirs, NOW), live);
}

#[test]
fn a_dropped_transport_redials_without_duplicate_rows_and_dies_with_the_runtime() {
    let (temp, dirs) = dirs();
    init(&dirs, false);
    let welcome = json!({"type":"welcome", "device":CALLER, "work":false});
    let jobs = json!({"type":"jobs", "jobs":[job_json(OTHER, false)]});
    let command = vec![
        "sh".into(),
        "-c".into(),
        r#"
        read -r hello || exit 1
        printf '%s\n' "$2"
        if mkdir "$1/first" 2>/dev/null; then
            read -r jobs || exit 1
            printf '%s\n' "$3"
            exit
        fi
        printf '%s\n' "$$" > "$1/pid"
        while read -r message; do
            if test -f "$1/resume"; then printf '%s\n' "$3"; fi
        done
        "#
        .into(),
        "link-fixture".into(),
        temp.path().to_str().unwrap().into(),
        welcome.to_string(),
        jobs.to_string(),
    ];
    install_peer(&dirs, "Linux", CALLER, false, Some(command));
    let timing = Timing {
        handshake: Duration::from_millis(300),
        heartbeat: Duration::from_millis(10),
        stale: Duration::from_millis(100),
        tick: Duration::from_millis(3),
        retry_min: Duration::from_millis(4),
        retry_max: Duration::from_millis(20),
    };
    let (wake, events) = mpsc::channel();
    let clock = Arc::new(AtomicU64::new(0));
    let now = {
        let clock = Arc::clone(&clock);
        move || NOW + Duration::from_millis(clock.load(Ordering::Relaxed))
    };
    let wake_dirs = dirs.clone();
    let wake_now = now.clone();
    let runtime = Runtime::with_timing(
        dirs.clone(),
        true,
        move || {
            let status = wake_dirs
                .view(
                    &wake_dirs.config().unwrap().unwrap(),
                    wake_now(),
                    timing.stale,
                )
                .unwrap();
            let _ = wake.send(status[0].reachable);
        },
        timing,
        now.clone(),
    )
    .unwrap()
    .unwrap();
    while !events.recv_timeout(Duration::from_secs(2)).unwrap() {}
    let live = dirs
        .view(&dirs.config().unwrap().unwrap(), now(), timing.stale)
        .unwrap();
    assert_eq!(live[0].jobs.len(), 1);
    clock.store(100, Ordering::Relaxed);
    assert!(!events.recv_timeout(Duration::from_secs(2)).unwrap());
    fs::write(temp.path().join("resume"), b"").unwrap();
    assert!(events.recv_timeout(Duration::from_secs(2)).unwrap());
    let after = dirs
        .view(&dirs.config().unwrap().unwrap(), now(), timing.stale)
        .unwrap();
    assert_eq!(after, live);
    let pid: libc::pid_t = fs::read_to_string(temp.path().join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let started = Instant::now();
    drop(runtime);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
}

#[test]
fn a_stalled_ssh_handshake_cannot_delay_a_healthy_peers_jobs_or_reconnect_it() {
    let (tmp, dirs) = dirs();
    init(&dirs, false);
    let fixture = |script: &str, args: Vec<String>| {
        let mut command = vec![
            "sh".into(),
            "-c".into(),
            script.into(),
            "link-fixture".into(),
            tmp.path().to_str().unwrap().into(),
        ];
        command.extend(args);
        Some(command)
    };
    install_peer(
        &dirs,
        "asleep",
        CALLER,
        false,
        fixture(
            r#"read -r hello && echo started > "$1/stalled" && read -r never"#,
            vec![],
        ),
    );
    let welcome = json!({"type":"welcome", "device":OTHER, "work":false});
    let jobs = json!({"type":"jobs", "jobs":[job_json(OTHER, false)]});
    install_peer(
        &dirs,
        "online",
        OTHER,
        false,
        fixture(
            r#"read -r hello || exit 1
            echo started >> "$1/online"
            echo "$2"
            while read -r line; do
                if test -e "$1/job"; then echo "$3"; else echo '{"type":"jobs","jobs":[]}'; fi
            done"#,
            vec![welcome.to_string(), jobs.to_string()],
        ),
    );
    let timing = Timing {
        handshake: Duration::from_secs(30),
        heartbeat: Duration::from_millis(20),
        tick: Duration::from_millis(3),
        ..Timing::DEFAULT
    };
    let _runtime = Runtime::with_timing(dirs.clone(), true, || {}, timing, || NOW)
        .unwrap()
        .unwrap();
    await_condition(|| tmp.path().join("stalled").is_file() && peer_view(&dirs, NOW)[1].reachable);
    dirs.unpair("asleep").unwrap();
    fs::write(tmp.path().join("job"), "").unwrap();
    await_condition(|| peer_view(&dirs, NOW)[0].jobs.len() == 1);
    assert_eq!(
        fs::read_to_string(tmp.path().join("online"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn dropping_or_unpairing_interrupts_a_blocked_dialer_and_reaps_the_child() {
    for unpair in [false, true] {
        let (temp, dirs) = dirs();
        init(&dirs, false);
        let path = temp.path().join("pid");
        install_peer(
            &dirs,
            "Linux",
            CALLER,
            false,
            Some(vec![
                "sh".into(),
                "-c".into(),
                "read -r hello || exit 1; printf '%s\\n' \"$$\" > \"$1\"; read -r nothing".into(),
                "link-fixture".into(),
                path.to_str().unwrap().into(),
            ]),
        );
        let long = Duration::from_secs(30);
        let (wake, event) = mpsc::channel();
        let runtime = Runtime::with_timing(
            dirs.clone(),
            true,
            move || {
                let _ = wake.send(());
            },
            Timing {
                tick: long,
                handshake: long,
                ..Timing::DEFAULT
            },
            || NOW,
        )
        .unwrap()
        .unwrap();
        event.recv_timeout(Duration::from_secs(1)).unwrap();
        let mut pid = None;
        await_condition(|| {
            pid = fs::read_to_string(&path)
                .ok()
                .and_then(|text| text.trim().parse::<libc::pid_t>().ok());
            pid.is_some()
        });
        let pid = pid.unwrap();
        let started = Instant::now();
        if unpair {
            dirs.unpair("Linux").unwrap();
            event.recv_timeout(Duration::from_secs(1)).unwrap();
        } else {
            drop(runtime);
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }
}

#[test]
fn unpair_wakes_an_acceptor_before_its_next_tick() {
    let (_temp, dirs) = dirs();
    init(&dirs, false);
    install_peer(&dirs, "Linux", CALLER, false, None);
    let long = Duration::from_secs(30);
    let (mut socket, acceptor) = server(
        &dirs,
        Timing {
            tick: long,
            heartbeat: long,
            ..Timing::DEFAULT
        },
        NOW,
    );
    send(&mut socket, &hello(CALLER, KEY));
    assert_eq!(recv(&mut socket)["type"], "welcome");
    assert_eq!(recv(&mut socket)["type"], "jobs");
    socket
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    dirs.unpair("Linux").unwrap();
    assert_eq!(socket.read_line(&mut String::new()).unwrap(), 0);
    acceptor.join().unwrap().unwrap();
}

#[test]
fn large_status_frames_can_travel_in_both_directions_at_once() {
    fn exchange(socket: UnixStream, sent: u8, expected: u8) {
        use std::os::fd::AsRawFd;

        let size: libc::c_int = 4096;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    socket.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw const size).cast(),
                    std::mem::size_of_val(&size) as libc::socklen_t,
                )
            },
            0
        );
        let mut stream = Stream::new(socket.try_clone().unwrap(), socket).unwrap();
        let mut bytes = vec![sent; 60 * 1024];
        bytes.push(b'\n');
        let mut remaining = bytes.as_slice();
        let deadline = Instant::now() + Duration::from_secs(2);
        let transport::Frame::Line(received) =
            stream.exchange(&mut remaining, deadline, None).unwrap()
        else {
            panic!("completing this frame requires reading and writing concurrently");
        };
        assert_eq!(received, vec![expected; 60 * 1024]);
        if !remaining.is_empty() {
            let _ = stream.exchange(&mut remaining, deadline, None).unwrap();
        }
        assert!(remaining.is_empty());
    }

    let (left, right) = UnixStream::pair().unwrap();
    let remote = thread::spawn(move || exchange(right, b'R', b'L'));
    exchange(left, b'L', b'R');
    remote.join().unwrap();
}

#[test]
fn a_dialed_peer_cannot_change_its_enrolled_class() {
    let (temp, dirs) = dirs();
    init(&dirs, false);
    let marker = temp.path().join("received-hello");
    let command = vec![
        "sh".into(),
        "-c".into(),
        "read -r hello || exit 1; : > \"$1\"; printf '%s\\n' \"$2\"; read -r jobs || exit; printf '%s\\n' \"$3\"".into(),
        "link-fixture".into(),
        marker.to_str().unwrap().into(),
        json!({"type":"welcome", "device":CALLER, "work":false}).to_string(),
        json!({"type":"jobs", "jobs":[job_json(OTHER, true)]}).to_string(),
    ];
    install_peer(&dirs, "Workbox", CALLER, true, Some(command));
    let config = dirs.config().unwrap().unwrap();
    assert!(!protocol::dial(
        &dirs,
        &config.peers[0],
        Timing::DEFAULT,
        &|| NOW,
        None
    ));
    assert!(marker.exists());
    let status = peer_view(&dirs, NOW);
    assert!(!status[0].reachable && status[0].jobs.is_empty());
}

fn project(key: &str, path: &str) -> projects::Project {
    serde_json::from_value(json!({"key":key, "path":path})).unwrap()
}

fn project_view(dirs: &Dirs) -> Vec<ProjectView> {
    dirs.projects(&dirs.config().unwrap().unwrap()).unwrap()
}

fn linked(path: Option<&str>, peer: Option<&str>) -> ProjectView {
    ProjectView {
        path: path.map(str::to_owned),
        peers: vec![("Linux".to_owned(), peer.map(str::to_owned))],
    }
}

#[test]
fn linked_projects_match_a_peers_by_first_commit_and_each_session_starts_without_them() {
    let (_tmp, dirs) = dirs();
    init(&dirs, false);
    install_peer(&dirs, "Linux", CALLER, false, None);
    assert_eq!(
        dirs.link_project(project(PROJECT, "/mac/crit")).unwrap(),
        None
    );
    let timing = Timing {
        tick: Duration::from_millis(3),
        ..Timing::DEFAULT
    };
    let (mut client, session) = server(&dirs, timing, NOW);
    send(&mut client, &hello(CALLER, KEY));
    assert_eq!(recv(&mut client)["type"], "welcome");
    assert_eq!(recv(&mut client)["type"], "jobs");
    assert_eq!(
        recv(&mut client),
        json!({"type":"projects", "projects":[{"key":PROJECT, "path":"/mac/crit"}]})
    );
    assert_eq!(
        dirs.link_project(project(PROJECT, "/mac/moved")).unwrap(),
        Some("/mac/crit".to_owned())
    );
    assert_eq!(
        recv(&mut client),
        json!({"type":"projects", "projects":[{"key":PROJECT, "path":"/mac/moved"}]})
    );

    send(
        &mut client,
        &json!({"type":"projects", "projects":[
            {"key":PROJECT, "path":"/linux/crit", "private":"ignore me"},
            {"key":OTHER_PROJECT, "path":"/linux/other"},
        ]}),
    );
    let both = [
        linked(Some("/mac/moved"), Some("/linux/crit")),
        linked(None, Some("/linux/other")),
    ];
    await_condition(|| project_view(&dirs) == both);
    let cached = dirs.root.join(format!("projects/{CALLER}.json"));
    assert!(!fs::read_to_string(&cached).unwrap().contains("ignore me"));

    let many: Vec<_> = (0..65)
        .map(|i| json!({"key":format!("{i:040x}"), "path":"/linux/many"}))
        .collect();
    for projects in [
        json!([{"key":PROJECT, "path":"relative/crit"}]),
        json!([{"key":PROJECT, "path":"/linux/hidden\ncontrol"}]),
        json!([{"key":PROJECT, "path":format!("/{}", "a".repeat(512))}]),
        json!([{"key":"../wrong", "path":"/linux/crit"}]),
        json!([{"key":PROJECT, "path":"/linux/a"}, {"key":PROJECT, "path":"/linux/b"}]),
        json!(many),
    ] {
        send(
            &mut client,
            &json!({"type":"projects", "projects":projects}),
        );
    }
    client.get_mut().shutdown(Shutdown::Write).unwrap();
    session.join().unwrap().unwrap();
    assert_eq!(project_view(&dirs), both);

    dirs.unlink_project("/mac/moved").unwrap();
    assert!(dirs.unlink_project("/mac/moved").is_err());
    let (mut client, _session) = server(&dirs, timing, NOW);
    send(&mut client, &hello(CALLER, KEY));
    assert_eq!(recv(&mut client)["type"], "welcome");
    await_condition(|| project_view(&dirs).is_empty());
    dirs.unpair("Linux").unwrap();
    assert!(!cached.exists());
}

#[test]
fn a_mixed_mac_grants_one_pair_and_keeps_work_classification_after_unlink() {
    let (_tmp, mac) = dirs();
    init(&mac, false);
    install_peer(&mac, "Workbox", CALLER, true, None);
    install_peer(&mac, "Linux", OTHER, false, None);
    let legacy = fs::read(mac.config.join("link.json")).unwrap();
    mac.trust_work("Workbox", true).unwrap();
    assert_eq!(legacy, fs::read(mac.config.join("link.json")).unwrap());
    assert!(mac.trust_work("Linux", true).is_err());
    let config = mac.config().unwrap().unwrap();
    let workbox = &config.peers[0];
    assert!(workbox.work_trusted);
    assert!(!mac.work_ready(workbox).unwrap());

    let work = project(PROJECT, "/air/company");
    let personal = project(OTHER_PROJECT, "/air/home");
    mac.link_classified_project(work.clone(), true).unwrap();
    mac.link_project(personal.clone()).unwrap();
    let requests = Requests { dirs: mac.clone() };
    let device = CALLER.parse().unwrap();
    assert!(
        requests
            .start(&device, Path::new(&work.path), None, "codex", None)
            .is_err()
    );
    let timing = Timing {
        tick: Duration::from_millis(4),
        ..Timing::DEFAULT
    };
    for (label, device, allowed, expected) in [
        ("Workbox", CALLER, true, &work),
        ("Linux", OTHER, false, &personal),
    ] {
        let (mut client, session) = server(&mac, timing, NOW);
        let mut msg = hello(device, KEY);
        msg["work_access"] = json!(true);
        msg["handoff"] = json!(true);
        send(&mut client, &msg);
        let welcome = recv(&mut client);
        assert_eq!(
            welcome["work_access"].as_bool().unwrap_or(false),
            allowed,
            "{label}"
        );
        assert_eq!(recv(&mut client)["type"], "jobs");
        assert_eq!(recv(&mut client)["projects"], json!([expected]));
        client.get_mut().shutdown(Shutdown::Write).unwrap();
        session.join().unwrap().unwrap();
    }
    assert!(mac.work_ready(workbox).unwrap());
    mac.trust_work("Workbox", false).unwrap();
    assert!(!mac.work_ready(workbox).unwrap());
    mac.unlink_project(&work.path).unwrap();
    let config = mac.config().unwrap().unwrap();
    assert!(config.project_is_work(&work.key));
    assert!(!config.can_share_project(&config.peers[1], &work.key));

    let job = published(CALLER, true);
    mac.classify_jobs(&mut [job.clone()]).unwrap();
    let mut restored = [published(CALLER, false)];
    mac.classify_jobs(&mut restored).unwrap();
    assert!(restored[0].work);
    assert!(
        Requests { dirs: mac.clone() }
            .authorize_local_job(&OTHER.parse().unwrap(), &job.id, None)
            .is_err()
    );
    mac.unpair("Workbox").unwrap();
    install_peer(&mac, "Workbox", CALLER, true, None);
    assert!(
        !mac.config()
            .unwrap()
            .unwrap()
            .peers
            .last()
            .unwrap()
            .work_trusted
    );
}

#[test]
fn mixed_profile_personal_views_allow_plain_and_empty_folders_and_protect_work_history() {
    let (temp, mac) = dirs();
    let root = temp.path().canonicalize().unwrap();
    init(&mac, false);
    install_peer(&mac, "Linux", OTHER, false, None);
    let git = |cwd: &Path, args: &[&str]| {
        let mut cmd = crate::worktree::git(cwd);
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Crit Test",
                "-c",
                "user.email=crit@example.invalid",
            ])
            .args(args);
        crate::worktree::checked(&mut cmd, "prepare test checkout").unwrap();
    };
    git(&root, &["init", "-q", "company"]);
    let company = root.join("company");
    git(
        &company,
        &["commit", "-q", "--allow-empty", "-m", "company fixture"],
    );
    mac.link_classified_project(projects::identify(&company).unwrap(), true)
        .unwrap();
    git(&root, &["clone", "-q", "company", "second-clone"]);
    git(
        &root,
        &[
            "clone",
            "-q",
            "--no-local",
            "--depth=1",
            "company",
            "shallow",
        ],
    );
    git(&root, &["init", "-q", "empty"]);
    fs::create_dir(root.join("personal")).unwrap();
    fs::create_dir_all(root.join("unreadable/.git")).unwrap();
    let requests = Requests { dirs: mac.clone() };
    let linux = OTHER.parse().unwrap();
    let job = published(CALLER, false).id;
    let view = |path: &Path| requests.authorize_local_job(&linux, &job, Some(path));
    view(&root.join("personal")).unwrap();
    view(&root.join("empty")).unwrap();
    git(
        &root.join("empty"),
        &["commit", "-q", "--allow-empty", "-m", "personal fixture"],
    );
    view(&root.join("empty")).unwrap();
    for path in ["company", "second-clone", "shallow", "unreadable"] {
        assert!(view(&root.join(path)).is_err(), "{path}");
    }
    git(
        &root.join("second-clone"),
        &["checkout", "-q", "--orphan", "draft"],
    );
    assert!(view(&root.join("second-clone")).is_err());
    fs::rename(company.join(".git"), root.join("relocated-git")).unwrap();
    fs::create_dir(company.join("component")).unwrap();
    assert!(view(&company.join("component")).is_err());
    mac.classify_jobs(&mut [published(CALLER, true)]).unwrap();
    assert!(view(&root.join("personal")).is_err());
}

#[test]
fn unapproved_work_profiles_neither_link_projects_nor_learn_a_peers() {
    let (_tmp, work) = dirs();
    init(&work, true);
    let error = work
        .link_project(project(PROJECT, "/work/crit"))
        .unwrap_err();
    assert!(error.to_string().contains("work profiles"), "{error}");

    let (_tmp, dirs) = dirs();
    init(&dirs, false);
    install_peer(&dirs, "Workbox", CALLER, true, None);
    dirs.link_project(project(PROJECT, "/mac/crit")).unwrap();
    let timing = Timing {
        tick: Duration::from_millis(3),
        heartbeat: Duration::from_millis(3),
        ..Timing::DEFAULT
    };
    let (mut client, session) = server(&dirs, timing, NOW);
    send(&mut client, &hello(CALLER, KEY));
    assert_eq!(recv(&mut client)["type"], "welcome");
    send(
        &mut client,
        &json!({"type":"projects", "projects":[{"key":PROJECT, "path":"/work/crit"}]}),
    );
    // A status frame after the project frame shows the session has read both.
    send(
        &mut client,
        &json!({"type":"jobs", "jobs":[job_json(OTHER, true)]}),
    );
    await_condition(|| peer_view(&dirs, NOW)[0].reachable);
    client.get_mut().shutdown(Shutdown::Write).unwrap();
    session.join().unwrap().unwrap();
    let mut line = String::new();
    while client.read_line(&mut line).unwrap() != 0 {
        assert!(line.starts_with("{\"type\":\"jobs\""), "{line}");
        line.clear();
    }
    assert_eq!(
        project_view(&dirs),
        [ProjectView {
            path: Some("/mac/crit".to_owned()),
            peers: Vec::new(),
        }]
    );
    assert!(!dirs.root.join("projects").exists());
}

#[test]
fn a_queued_start_is_refused_locally_after_its_project_becomes_work() {
    let (_tmp, mac) = dirs();
    init(&mac, false);
    install_peer(&mac, "Linux", CALLER, false, None);
    let checkout = project(PROJECT, "/air/checkout");
    mac.link_project(checkout.clone()).unwrap();
    let requests = Requests { dirs: mac.clone() };
    let device = CALLER.parse().unwrap();
    let request = requests
        .start(&device, Path::new(&checkout.path), None, "codex", None)
        .unwrap();
    mac.link_classified_project(checkout, true).unwrap();

    let (mut client, session) = server(&mac, Timing::DEFAULT, SystemTime::now());
    send(&mut client, &hello(CALLER, KEY));
    assert_eq!(recv(&mut client)["type"], "welcome");
    assert_eq!(recv(&mut client)["type"], "jobs");
    await_condition(|| {
        requests.inbox(false, |_| false, |r| r == &request).unwrap().iter().any(|note|
        matches!(note, Inbound::Answer { ok: false, request: denied, .. } if denied == &request))
    });
    client.get_mut().shutdown(Shutdown::Write).unwrap();
    let mut line = String::new();
    while client.read_line(&mut line).unwrap() != 0 {
        assert_ne!(
            serde_json::from_str::<Value>(&line).unwrap()["type"],
            "start"
        );
        line.clear();
    }
    session.join().unwrap().unwrap();
}

fn recv_type(socket: &mut BufReader<UnixStream>, wanted: &str) -> Value {
    loop {
        let message = recv(socket);
        if message["type"] == wanted {
            return message;
        }
    }
}

#[test]
fn requests_cross_a_session_once_and_wait_for_the_window_that_publishes() {
    const ASKED: &str = "33333333333333333333333333333333";
    const MOVED: &str = "44444444444444444444444444444444";
    let (_tmp, dirs) = dirs();
    init(&dirs, false);
    install_peer(&dirs, "Linux", CALLER, false, None);
    dirs.link_project(project(PROJECT, "/mac/crit")).unwrap();
    let requests = Requests::new(&dirs.config, &dirs.state);
    let device: DeviceId = CALLER.parse().unwrap();
    let timing = Timing {
        tick: Duration::from_millis(3),
        ..Timing::DEFAULT
    };
    let (mut client, session) = server(&dirs, timing, SystemTime::now());
    send(&mut client, &hello(CALLER, KEY));
    assert_eq!(recv(&mut client)["type"], "welcome");

    let request = requests
        .start(
            &device,
            Path::new("/mac/crit"),
            Some("/linux/crit-topic"),
            "codex",
            None,
        )
        .unwrap();
    assert_eq!(
        recv_type(&mut client, "start"),
        json!({
            "type":"start", "request":request.to_string(), "project":PROJECT,
            "path":"/linux/crit-topic", "program":"codex",
        })
    );
    assert!(
        requests
            .start(&device, Path::new("/mac/other"), None, "codex", None)
            .is_err()
    );

    // No window publishes this profile's jobs: the peer hears so at once.
    let start = json!({"type":"start", "request":ASKED, "project":PROJECT, "program":"codex"});
    send(&mut client, &start);
    assert_eq!(
        recv_type(&mut client, "result"),
        json!({"type":"result", "request":ASKED, "ok":false, "text":"Crit is not open there"})
    );
    assert!(
        requests
            .inbox(true, |_| true, |_| false)
            .unwrap()
            .is_empty()
    );

    let _publisher = dirs.register(true).unwrap();
    for invalid in [
        json!({"type":"start", "request":ASKED, "project":PROJECT, "program":"codex", "path":"relative"}),
        json!({"type":"start", "request":ASKED, "project":PROJECT, "program":"rm -rf"}),
        json!({"type":"start", "request":ASKED, "project":PROJECT, "program":"codex", "resume":"a\nb"}),
        json!({"type":"start", "request":"short", "project":PROJECT, "program":"codex"}),
        json!({"type":"result", "request":request.to_string(), "ok":false, "text":"a\u{1b}[2Jb"}),
    ] {
        send(&mut client, &invalid);
    }
    send(&mut client, &start);
    send(
        &mut client,
        &json!({"type":"move", "request":MOVED, "job":OTHER}),
    );
    // A window that does not publish leaves a peer's requests to the one that does.
    let mut inbound = Vec::new();
    await_condition(|| {
        assert!(
            requests
                .inbox(false, |_| false, |_| false)
                .unwrap()
                .is_empty()
        );
        inbound.extend(requests.inbox(true, |_| true, |_| false).unwrap());
        inbound.len() == 2
    });
    // Independent inbox files have no delivery order.
    inbound.sort_unstable_by_key(|note| !matches!(note, Inbound::Start { .. }));
    let [
        Inbound::Start {
            request: started,
            device: from,
            checkout,
            path,
            program,
            resume: None,
        },
        Inbound::Move {
            request: moved,
            job,
            ..
        },
    ] = &inbound[..]
    else {
        panic!("unexpected requests {inbound:?}");
    };
    assert_eq!(
        (started.to_string(), moved.to_string()),
        (ASKED.into(), MOVED.into())
    );
    assert_eq!((from, job.to_string()), (&device, OTHER.to_owned()));
    assert_eq!(
        (checkout, path),
        (&PathBuf::from("/mac/crit"), &PathBuf::from("/mac/crit"))
    );
    assert_eq!(program, "codex");

    // A project that is not linked here is refused by the window that would have opened it.
    send(
        &mut client,
        &json!({"type":"start", "request":ASKED, "project":OTHER_PROJECT, "program":"codex"}),
    );
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let window = {
        let (requests, closed) = (requests.clone(), Arc::clone(&closed));
        thread::spawn(move || {
            while !closed.load(Ordering::Acquire) {
                assert!(
                    requests
                        .inbox(true, |_| true, |_| false)
                        .unwrap()
                        .is_empty()
                );
                thread::sleep(Duration::from_millis(2));
            }
        })
    };
    let refused = recv_type(&mut client, "result");
    closed.store(true, Ordering::Release);
    window.join().unwrap();
    assert_eq!(
        (&refused["request"], &refused["ok"]),
        (&json!(ASKED), &json!(false))
    );
    assert!(refused["text"].as_str().unwrap().contains("not linked"));

    // An answer waits for the window that made the request, whichever it is.
    requests.answer(&device, started, true, "").unwrap();
    assert_eq!(
        recv_type(&mut client, "result"),
        json!({"type":"result", "request":ASKED, "ok":true, "text":""})
    );
    send(
        &mut client,
        &json!({"type":"result", "request":request.to_string(), "ok":true, "text":""}),
    );
    let mut answers = Vec::new();
    await_condition(|| {
        assert!(
            requests
                .inbox(true, |_| true, |_| false)
                .unwrap()
                .is_empty()
        );
        answers.extend(
            requests
                .inbox(false, |_| false, |known| *known == request)
                .unwrap(),
        );
        !answers.is_empty()
    });
    assert!(
        matches!(&answers[..], [Inbound::Answer { device: sender, request: answered, ok: true, text }] if *sender == device && *answered == request && text.is_empty())
    );

    client.get_mut().shutdown(Shutdown::Write).unwrap();
    session.join().unwrap().unwrap();
    dirs.unpair("Linux").unwrap();
    assert!(!dirs.root.join(format!("inbox/{CALLER}")).exists());
}

#[test]
fn a_work_peer_cannot_start_move_or_close_a_job() {
    let (_tmp, dirs) = dirs();
    init(&dirs, false);
    install_peer(&dirs, "Workbox", CALLER, true, None);
    dirs.link_project(project(PROJECT, "/mac/crit")).unwrap();
    let _publisher = dirs.register(true).unwrap();
    let requests = Requests::new(&dirs.config, &dirs.state);
    let device: DeviceId = CALLER.parse().unwrap();
    let view = RequestId::random().unwrap();
    assert!(
        requests
            .close_view(&device, &OTHER.parse().unwrap(), &view)
            .unwrap_err()
            .to_string()
            .contains("Work")
    );
    assert!(
        requests
            .start(&device, Path::new("/mac/crit"), None, "codex", None)
            .is_err()
    );
    let timing = Timing {
        tick: Duration::from_millis(3),
        heartbeat: Duration::from_millis(3),
        ..Timing::DEFAULT
    };
    let (mut client, session) = server(&dirs, timing, SystemTime::now());
    send(&mut client, &hello(CALLER, KEY));
    assert_eq!(recv(&mut client)["type"], "welcome");
    send(
        &mut client,
        &json!({"type":"start", "request":OTHER, "project":PROJECT, "program":"codex"}),
    );
    send(
        &mut client,
        &json!({"type":"move", "request":OTHER, "job":OTHER}),
    );
    send(
        &mut client,
        &json!({"type":"close", "request":OTHER, "job":OTHER, "view":view}),
    );
    // A status frame after the requests shows the session has read them.
    send(
        &mut client,
        &json!({"type":"jobs", "jobs":[job_json(OTHER, true)]}),
    );
    await_condition(|| peer_view(&dirs, SystemTime::now())[0].reachable);
    client.get_mut().shutdown(Shutdown::Write).unwrap();
    session.join().unwrap().unwrap();
    let mut line = String::new();
    while client.read_line(&mut line).unwrap() != 0 {
        assert!(line.starts_with("{\"type\":\"jobs\""), "{line}");
        line.clear();
    }
    assert!(!dirs.root.join("inbox").exists());
    assert!(requests.inbox(true, |_| true, |_| true).unwrap().is_empty());
}

#[test]
fn an_offline_personal_peer_is_never_queued_a_close() {
    let (_root, dirs) = dirs();
    init(&dirs, false);
    install_peer(&dirs, "Mac", CALLER, false, None);
    let device = CALLER.parse().unwrap();
    let job = OTHER.parse().unwrap();
    let view = RequestId::random().unwrap();
    let requests = Requests::new(&dirs.config, &dirs.state);
    let peer = &dirs.config().unwrap().unwrap().peers[0];
    for last_heartbeat in [None, Some(NOW)] {
        if let Some(stale) = last_heartbeat {
            dirs.receive(peer, vec![published(OTHER, false)], None, stale)
                .unwrap();
        }
        let error = requests.close_view(&device, &job, &view).unwrap_err();
        assert!(error.to_string().contains("Mac is disconnected"));
        assert!(
            dirs.take_outbox(&device, SystemTime::now())
                .unwrap()
                .is_empty()
        );
    }
}
