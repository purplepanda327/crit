use portable_pty::{CommandBuilder, PtySize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

mod pty;

const CRIT: &str = env!("CARGO_BIN_EXE_crit");
const LINUX_JOB: &str = "10000000000000000000000000000000";
const WORK_JOB: &str = "20000000000000000000000000000000";

struct Profile {
    home: PathBuf,
    config: PathBuf,
    state: PathBuf,
}

impl Profile {
    fn new(root: &Path, name: &str) -> Self {
        let home = root.join(name);
        let config = home.join("config");
        let state = home.join("state");
        Self {
            home,
            config,
            state,
        }
    }

    fn argv(&self) -> Vec<String> {
        vec![
            "env".into(),
            "CRIT_NO_SELF_UPDATE=1".into(),
            format!("HOME={}", self.home.display()),
            format!("XDG_CONFIG_HOME={}", self.config.display()),
            format!("XDG_STATE_HOME={}", self.state.display()),
            CRIT.into(),
            "link".into(),
        ]
    }

    fn command(&self) -> Command {
        command(&self.argv())
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn config_path(&self) -> PathBuf {
        self.config.join("crit/link.json")
    }

    fn config(&self) -> Value {
        serde_json::from_slice(&fs::read(self.config_path()).unwrap()).unwrap()
    }

    fn state_dir(&self) -> PathBuf {
        use sha2::{Digest, Sha256};
        let config = self.config.join("crit");
        self.state.join("crit/link").join(format!(
            "{:x}",
            Sha256::digest(config.as_os_str().as_encoded_bytes())
        ))
    }

    fn publisher(&self, job: Value) -> File {
        // Exercise the protocol separately from the real-window test below.
        let state = self.state_dir();
        fs::create_dir_all(&state).unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(state.join("publisher.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        fs::write(
            state.join("activity.json"),
            json!({"jobs":[job]}).to_string(),
        )
        .unwrap();
        lock
    }
}

fn command(argv: &[String]) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd
}

fn pair(
    dialer: &Profile,
    acceptor: &Profile,
    local_label: &str,
    remote_label: &str,
) -> (String, Vec<String>) {
    let code = acceptor.ok(&["invite", remote_label]).trim().to_owned();
    let mut argv = acceptor.argv();
    argv.push("serve".into());
    let mut args = vec!["pair", local_label, "--code", &code, "--"];
    args.extend(argv.iter().map(String::as_str));
    dialer.ok(&args);
    (code, argv)
}

struct Transport {
    child: Child,
    tx: ChildStdin,
    rx: BufReader<ChildStdout>,
}

impl Transport {
    fn new(mut cmd: Command) -> Self {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let tx = child.stdin.take().unwrap();
        let rx = BufReader::new(child.stdout.take().unwrap());
        Self { child, tx, rx }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.tx, "{message}").unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        self.rx.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("invalid reply {line:?}"))
    }

    fn authenticate(&mut self, device: &Value, key: &Value, local: &Value) {
        self.send(&json!({"type":"hello", "version":1, "device":device, "key":key}));
        assert_eq!(
            self.recv(),
            json!({"type":"welcome", "device":local["device"], "work":local["work"]})
        );
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn connect(
    dialer: &Profile,
    acceptor: &Profile,
    label: &str,
    expected: &[String],
) -> (Transport, Transport) {
    let a = dialer.config();
    let b = acceptor.config();
    let peer = a["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["label"] == label)
        .unwrap();
    let argv: Vec<String> = serde_json::from_value(peer["command"].clone()).unwrap();
    assert_eq!(argv, expected);
    let mut remote = Transport::new(command(&argv));
    let mut local_cmd = dialer.command();
    local_cmd.arg("serve");
    let mut local = Transport::new(local_cmd);
    remote.authenticate(&a["device"], &peer["key"], &b);
    local.authenticate(&b["device"], &peer["key"], &a);
    let remote_jobs = remote.recv();
    let local_jobs = local.recv();
    remote.send(&local_jobs);
    local.send(&remote_jobs);
    (local, remote)
}

fn wait_status(profile: &Profile, description: &str, ready: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let status = profile.ok(&["status"]);
        if ready(&status) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "status did not show {description}: {status}"
        );
        thread::sleep(Duration::from_millis(3));
    }
}

fn await_status(profile: &Profile, text: &str) -> String {
    wait_status(profile, text, |status| status.contains(text))
}

fn assert_state_excludes(dir: &Path, text: &str) {
    for item in fs::read_dir(dir).unwrap() {
        let path = item.unwrap().path();
        assert!(!path.to_string_lossy().contains(text));
        if path.is_dir() {
            assert_state_excludes(&path, text);
        } else {
            assert!(!String::from_utf8_lossy(&fs::read(&path).unwrap()).contains(text));
        }
    }
}

#[test]
fn link_status_is_private_to_direct_peers_and_stops_when_the_publisher_exits() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    let workbox = Profile::new(temp.path(), "workbox");
    linux.ok(&["init"]);
    mac.ok(&["init"]);
    workbox.ok(&["init", "--work"]);
    assert!(!linux.run(&["init"]).status.success());
    let (_, linux_argv) = pair(&mac, &linux, "Linux", "Mac");
    let (_, work_argv) = pair(&mac, &workbox, "Workbox", "Mac");
    let linux_window = linux.publisher(
        json!({"id":LINUX_JOB, "state":"running", "work":false, "description":"fix issue"}),
    );
    let _work_window = workbox.publisher(
        json!({"id":WORK_JOB, "state":"waiting", "work":true, "description":"company job"}),
    );

    let (mut mac_linux, mut linux_mac) = connect(&mac, &linux, "Linux", &linux_argv);
    let (_mac_work, _work_mac) = connect(&mac, &workbox, "Workbox", &work_argv);
    await_status(&mac, "Linux · running");
    let status = await_status(&mac, "Workbox · waiting");
    let mac_id = mac.config()["device"].as_str().unwrap().to_owned();
    assert!(status.starts_with(&format!("personal {mac_id}\n")));
    assert!(status.contains("Linux (personal): connected"));
    assert!(status.contains("Workbox (work): connected"));
    assert!(status.contains(&format!("{LINUX_JOB} Linux · running: fix issue")));
    assert!(status.contains(&format!("{WORK_JOB} Workbox · waiting: company job")));
    let work_id = workbox.config()["device"].as_str().unwrap().to_owned();
    let cached: Value = serde_json::from_slice(
        &fs::read(mac.state_dir().join(format!("peers/{work_id}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(cached["jobs"][0]["work"], true);
    let linux_status = await_status(&linux, "Mac (personal): connected");
    assert!(!linux_status.contains("Workbox"));
    for private in ["Workbox", "company job", WORK_JOB, &work_id] {
        assert_state_excludes(&linux.state_dir(), private);
    }
    assert_eq!(
        fs::metadata(mac.config_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    drop(linux_window);
    let stopped = linux_mac.recv();
    assert_eq!(stopped["jobs"][0]["state"], "stopped");
    mac_linux.send(&stopped);
    await_status(&mac, "Linux · stopped");
    mac.ok(&["unpair", "Linux"]);
    assert!(!mac.ok(&[]).contains("Linux"));
    let linux_id = linux.config()["device"].as_str().unwrap().to_owned();
    assert!(
        !mac.state_dir()
            .join(format!("peers/{linux_id}.json"))
            .exists()
    );
}

fn git(directory: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args([
            "-c",
            "user.name=Crit Test",
            "-c",
            "user.email=crit@example.invalid",
        ])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

#[test]
fn a_project_linked_on_two_devices_shows_both_checkouts_and_unlinks_by_path() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    linux.ok(&["init"]);
    mac.ok(&["init"]);
    let (_, linux_argv) = pair(&mac, &linux, "Linux", "Mac");

    let development = linux.home.join("development");
    fs::create_dir_all(development.join("crit")).unwrap();
    git(&development.join("crit"), &["init", "-q", "-b", "main"]);
    git(
        &development.join("crit"),
        &["commit", "-q", "--allow-empty", "-m", "initial"],
    );
    let code = mac.home.join("code");
    fs::create_dir_all(&code).unwrap();
    git(
        &code,
        &["clone", "-q", "../../linux/development/crit", "crit"],
    );
    fs::create_dir(code.join("crit/src")).unwrap();
    let linux_checkout = development.join("crit").canonicalize().unwrap();
    let mac_checkout = code.join("crit").canonicalize().unwrap();
    let (linux_checkout, mac_checkout) = (
        linux_checkout.to_str().unwrap(),
        mac_checkout.to_str().unwrap(),
    );

    assert_eq!(
        linux.ok(&["project", linux_checkout]),
        format!("Linked {linux_checkout}\n")
    );
    let output = mac
        .command()
        .current_dir(code.join("crit/src"))
        .arg("project")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("Linked {mac_checkout}\n")
    );
    let outside = mac.run(&["project", temp.path().to_str().unwrap()]);
    assert!(!outside.status.success());

    let (mut mac_linux, mut linux_mac) = connect(&mac, &linux, "Linux", &linux_argv);
    let linux_projects = linux_mac.recv();
    assert_eq!(linux_projects["type"], "projects");
    mac_linux.send(&linux_projects);
    linux_mac.send(&mac_linux.recv());
    let status = await_status(&mac, &format!("  Linux: {linux_checkout}\n"));
    assert!(status.contains(&format!(
        "project crit: {mac_checkout}\n  Linux: {linux_checkout}\n"
    )));
    await_status(
        &linux,
        &format!("project crit: {linux_checkout}\n  Mac: {mac_checkout}\n"),
    );

    assert_eq!(
        mac.ok(&["project", "--remove", mac_checkout]),
        format!("Unlinked {mac_checkout}\n")
    );
    assert!(mac.ok(&["status"]).contains(&format!(
        "project crit: not linked here\n  Linux: {linux_checkout}\n"
    )));
}

fn git_output(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn send(profile: &Profile, checkout: &Path, label: &str) -> Output {
    profile
        .command()
        .current_dir(checkout)
        .args(["send", label])
        .output()
        .unwrap()
}

/// The checkout named by `Sent crit to LABEL: PATH (branch BRANCH)`.
#[track_caller]
fn landed(sent: &Output, label: &str, branch: &str) -> PathBuf {
    let stdout = String::from_utf8_lossy(&sent.stdout);
    stdout
        .strip_prefix(&format!("Sent crit to {label}: "))
        .and_then(|rest| rest.strip_suffix(&format!(" (branch {branch})\n")))
        .unwrap_or_else(|| {
            panic!(
                "unexpected output {stdout:?}: {}",
                String::from_utf8_lossy(&sent.stderr)
            )
        })
        .into()
}

#[test]
fn handoff_publishes_only_commits_and_an_offline_provider_never_blocks_the_copy() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    let (receiver, sender) = linked_checkouts(&linux, &mac);
    let upstream = temp.path().join("bare.git");
    git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            sender.to_str().unwrap(),
            "bare.git",
        ],
    );
    git(
        &sender,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:Alice/app.git",
        ],
    );
    git(
        &receiver,
        &["remote", "add", "origin", "https://github.com/alice/app"],
    );
    let dir = mac.config.join("crit/github");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("account.json"),
        r#"{"host":"github.com","user":"alice"}"#,
    )
    .unwrap();
    let bin = mac.home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("git"), include_str!("fixtures/hosted-git.sh")).unwrap();
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    let paths = std::env::var_os("PATH").unwrap();
    let real_git = std::env::split_paths(&paths)
        .map(|path| path.join("git"))
        .find(|path| path.is_file())
        .unwrap();
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&paths))).unwrap();
    let transfer = |destination: &Path| {
        let output = mac
            .command()
            .current_dir(&sender)
            .args(["send", "Linux"])
            .env("PATH", &path)
            .env("TEST_GIT", &real_git)
            .env("TEST_UPSTREAM", destination)
            .output()
            .unwrap();
        landed(&output, "Linux", "main")
    };
    fs::write(sender.join("file"), "committed").unwrap();
    git(&sender, &["add", "file"]);
    git(&sender, &["commit", "-qm", "publish"]);
    let head = git_output(&sender, &["rev-parse", "HEAD"]);
    fs::write(sender.join("file"), "staged").unwrap();
    git(&sender, &["add", "file"]);
    fs::write(sender.join("file"), "uncommitted").unwrap();
    fs::write(sender.join("draft"), "private").unwrap();
    assert_eq!(transfer(&upstream), receiver);
    assert_eq!(
        fs::read_to_string(receiver.join("file")).unwrap(),
        "uncommitted"
    );
    assert_eq!(
        fs::read_to_string(receiver.join("draft")).unwrap(),
        "private"
    );
    assert_eq!(git_output(&sender, &["show", ":file"]), "staged");
    let status = dir.join("last-sync");
    eventually("publish helper did not return", || status.is_file());
    assert!(
        fs::read_to_string(&status)
            .unwrap()
            .contains("Pushed committed changes")
    );
    assert_eq!(git_output(&upstream, &["rev-parse", "HEAD"]), head);
    assert_eq!(git_output(&upstream, &["show", "HEAD:file"]), "committed");
    assert_eq!(git_output(&sender, &["rev-parse", "origin/main"]), head);
    assert_eq!(
        git_output(&upstream, &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main\n"
    );
    fs::remove_file(&status).unwrap();

    git(&receiver, &["restore", "file"]);
    fs::remove_file(receiver.join("draft")).unwrap();
    fs::write(sender.join("draft"), "offline").unwrap();
    assert_eq!(transfer(&temp.path().join("offline.git")), receiver);
    assert_eq!(
        fs::read_to_string(receiver.join("draft")).unwrap(),
        "offline"
    );
    eventually("failed push was not recorded", || status.is_file());
    assert!(fs::read_to_string(status).unwrap().contains("Push failed"));
    assert_eq!(git_output(&upstream, &["rev-parse", "HEAD"]), head);
}

#[test]
fn fork_with_the_same_first_commit_cannot_replace_a_different_hosted_project() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    let (receiver, sender) = linked_checkouts(&linux, &mac);
    git(
        &sender,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:alice/app.git",
        ],
    );
    git(
        &receiver,
        &["remote", "add", "origin", "https://github.com/bob/app"],
    );
    fs::write(sender.join("draft"), "private").unwrap();
    let out = send(&mac, &sender, "Linux");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("different remote repository"));
    assert!(!receiver.join("draft").exists());
    assert_eq!(
        git_output(&receiver, &["for-each-ref", "refs/crit/sync"]),
        ""
    );
}

#[test]
fn a_sent_checkout_lands_in_the_peers_linked_project_with_its_uncommitted_changes() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    linux.ok(&["init"]);
    mac.ok(&["init"]);
    let (_, linux_argv) = pair(&mac, &linux, "Linux", "Mac");

    let linux_checkout = linux.home.join("development/crit");
    fs::create_dir_all(&linux_checkout).unwrap();
    git(&linux_checkout, &["init", "-q", "-b", "main"]);
    fs::write(linux_checkout.join("tracked.txt"), "one\n").unwrap();
    fs::write(linux_checkout.join(".gitignore"), "ignored.txt\n").unwrap();
    git(&linux_checkout, &["add", "--all"]);
    git(&linux_checkout, &["commit", "-q", "-m", "one"]);
    let code = mac.home.join("code");
    fs::create_dir_all(&code).unwrap();
    git(
        &code,
        &["clone", "-q", "../../linux/development/crit", "crit"],
    );
    let mac_checkout = code.join("crit");

    git(&mac_checkout, &["switch", "-q", "-c", "topic"]);
    fs::write(mac_checkout.join("committed.txt"), "two\n").unwrap();
    git(&mac_checkout, &["add", "--all"]);
    git(&mac_checkout, &["commit", "-q", "-m", "two"]);
    fs::write(mac_checkout.join("tracked.txt"), "changed\n").unwrap();
    fs::write(mac_checkout.join("untracked.txt"), "new\n").unwrap();
    fs::write(mac_checkout.join("ignored.txt"), "local\n").unwrap();
    let uncommitted = " M tracked.txt\n?? untracked.txt\n";

    let unlinked = send(&mac, &mac_checkout, "Linux");
    assert!(!unlinked.status.success());
    let error = String::from_utf8_lossy(&unlinked.stderr);
    assert!(
        error.contains("Linux: the project is not linked on that device"),
        "{error}"
    );

    linux.ok(&["project", linux_checkout.to_str().unwrap()]);
    let sent = landed(&send(&mac, &mac_checkout, "Linux"), "Linux", "topic");
    assert!(sent.starts_with(linux.home.join("development").canonicalize().unwrap()));
    assert_ne!(sent, linux_checkout.canonicalize().unwrap());
    assert_eq!(git_output(&sent, &["log", "-1", "--format=%s"]), "two\n");
    assert_eq!(git_output(&sent, &["status", "--porcelain"]), uncommitted);
    assert_eq!(
        fs::read_to_string(sent.join("tracked.txt")).unwrap(),
        "changed\n"
    );
    assert_eq!(
        fs::read_to_string(sent.join("untracked.txt")).unwrap(),
        "new\n"
    );
    assert!(!sent.join("ignored.txt").exists());
    assert_eq!(
        git_output(&mac_checkout, &["status", "--porcelain"]),
        uncommitted
    );
    for repository in [&mac_checkout, &linux_checkout] {
        assert_eq!(git_output(repository, &["for-each-ref", "refs/crit"]), "");
    }

    // Linux cannot open a connection to the Mac: it offers, and the Mac fetches.
    mac.ok(&["project", mac_checkout.to_str().unwrap()]);
    fs::write(linux_checkout.join("tracked.txt"), "from linux\n").unwrap();
    let (mut mac_linux, mut linux_mac) = connect(&mac, &linux, "Linux", &linux_argv);
    let sender = {
        let mut command = linux.command();
        command.current_dir(&linux_checkout).args(["send", "Mac"]);
        thread::spawn(move || command.output().unwrap())
    };
    let offer = loop {
        let message = linux_mac.recv();
        if message["type"] == "offer" {
            break message;
        }
    };
    mac_linux.send(&offer);
    let sent = landed(&sender.join().unwrap(), "Mac", "main");
    assert!(sent.starts_with(code.canonicalize().unwrap()));
    assert_eq!(
        git_output(&sent, &["status", "--porcelain"]),
        " M tracked.txt\n"
    );
    assert_eq!(
        fs::read_to_string(sent.join("tracked.txt")).unwrap(),
        "from linux\n"
    );
    assert_eq!(
        git_output(&mac_checkout, &["status", "--porcelain"]),
        uncommitted
    );
    for repository in [&mac_checkout, &linux_checkout] {
        assert_eq!(git_output(repository, &["for-each-ref", "refs/crit"]), "");
    }
    assert!(
        !linux
            .state_dir()
            .join("offers")
            .read_dir()
            .is_ok_and(|mut offers| {
                offers.any(|device| device.unwrap().path().read_dir().unwrap().count() != 0)
            })
    );
}

struct Window {
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    frames: mpsc::Receiver<Vec<u8>>,
    screen: vt100::Parser,
}

impl Window {
    fn seed(profile: &Profile, project: impl AsRef<Path>, agent: &str) {
        let project = profile.home.join(project);
        fs::create_dir_all(&project).unwrap();
        let config = profile.config.join("crit/settings.json");
        let enabled = if agent == "shell" {
            vec![]
        } else {
            vec![agent]
        };
        fs::write(config, json!({"enabled":enabled}).to_string()).unwrap();
        let state = profile.state.join("crit");
        fs::create_dir_all(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let path = state.join("workspace.json");
        fs::write(
            &path,
            json!({
                "version": 1, "active_project": 0, "agent_cpu_limited": false,
                "native_keys": false,
                "projects": [{
                    "active": 0, "focus_secondary": false, "layout": "full",
                    "workspaces": [{"path": project, "selected": 0, "sessions": [{"kind": agent}]}],
                }],
            })
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let bin = profile.home.join("bin");
        fs::create_dir(&bin).unwrap();
        for program in ["git", "env"] {
            let real = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|directory| directory.join(program))
                .find(|path| path.is_file())
                .unwrap();
            std::os::unix::fs::symlink(real.canonicalize().unwrap(), bin.join(program)).unwrap();
        }
        if agent != "shell" {
            let path = bin.join(agent);
            fs::write(&path, format!(
                "#!/bin/sh\ncase \"$1\" in --version) echo 2.0.0-fixture; exit 0;; api) printf '%s\\n' '{{\"data\":[]}}'; exit 0;; esac\n\
                 printf '\\033]7501;state=working\\007{agent} pane ready\\n'\nexec /bin/sleep 30\n"
            )).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    fn open(profile: &Profile) -> Self {
        Self::open_at(profile, 25, 160)
    }

    fn open_at(profile: &Profile, rows: u16, cols: u16) -> Self {
        Self::open_with(profile, rows, cols, &[])
    }

    fn open_with(profile: &Profile, rows: u16, cols: u16, args: &[&str]) -> Self {
        Self::open_binary(profile, rows, cols, Path::new(CRIT), args)
    }

    fn open_binary(profile: &Profile, rows: u16, cols: u16, binary: &Path, args: &[&str]) -> Self {
        let pty = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new(binary);
        command.env("CRIT_NO_SELF_UPDATE", "1");
        command.arg("--no-kitty");
        command.args(args);
        command.cwd(&profile.home);
        for (key, value) in [
            ("HOME", profile.home.clone()),
            ("XDG_CONFIG_HOME", profile.config.clone()),
            ("XDG_STATE_HOME", profile.state.clone()),
            ("XDG_DATA_HOME", profile.home.join("data")),
            ("XDG_RUNTIME_DIR", profile.home.clone()),
            ("CRIT_SANDBOX", profile.home.join("sandbox")),
            ("PATH", profile.home.join("bin")),
        ] {
            command.env(key, value);
        }
        for (key, value) in [
            ("TERM", "xterm-256color"),
            ("SHELL", "/bin/sh"),
            ("PS1", "LOCAL_SHELL> "),
            ("OPENCODE_DISABLE_AUTOUPDATE", "1"),
            ("DISABLE_AUTOUPDATER", "1"),
        ] {
            command.env(key, value);
        }
        command.env_remove("CLAUDE_CONFIG_DIR");
        command.env_remove("NO_COLOR");
        let child = pty.slave.spawn_command(command).unwrap();
        drop(pty.slave);
        let writer = pty.master.take_writer().unwrap();
        let reader = pty.master.try_clone_reader().unwrap();
        let frames = pty::frames(reader);
        Self {
            child: Some(child),
            master: pty.master,
            writer,
            frames,
            screen: vt100::Parser::new(rows, cols, 0),
        }
    }

    fn send(&mut self, input: &[u8]) {
        self.writer.write_all(input).unwrap();
        self.writer.flush().unwrap();
    }

    #[track_caller]
    fn drive(&mut self, input: &[u8], expected: &str) -> String {
        self.drive_within(input, expected, Duration::from_secs(5))
    }

    /// `drive` for what another device has to answer first.
    #[track_caller]
    fn drive_within(&mut self, input: &[u8], expected: &str, patience: Duration) -> String {
        self.wait_for_frame(input, expected, patience, |screen| {
            let contents = screen.contents();
            contents.contains(expected).then_some(contents)
        })
    }

    #[track_caller]
    fn wait_for_frame<T>(
        &mut self,
        input: &[u8],
        expected: &str,
        patience: Duration,
        ready: impl Fn(&vt100::Screen) -> Option<T>,
    ) -> T {
        self.send(input);
        let deadline = Instant::now() + patience;
        loop {
            if let Some(result) = ready(self.screen.screen()) {
                return result;
            }
            let bytes = self
                .frames
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!(
                        "{expected} not visible ({error}):\n{}",
                        self.screen.screen().contents()
                    )
                });
            self.screen.process(&bytes);
        }
    }

    fn top_row(screen: &vt100::Screen) -> String {
        screen.rows(0, screen.size().1).next().unwrap()
    }

    #[track_caller]
    fn offload_unavailable(&mut self, input: &[u8], reason: &str) {
        self.wait_for_frame(
            input,
            "offload refusal and reason",
            Duration::from_secs(5),
            |screen| {
                let text = screen.contents();
                (text.contains("Offload unavailable") && text.contains(reason)).then_some(())
            },
        );
        self.wait_for_frame(
            b"\r",
            "return to the offload picker",
            Duration::from_secs(5),
            |screen| {
                let text = screen.contents();
                (text.contains("Offload jobs") && !text.contains("Offload unavailable"))
                    .then_some(())
            },
        );
    }

    #[track_caller]
    fn close_offload(&mut self) {
        self.wait_for_frame(
            b"\x1b",
            "close the offload picker",
            Duration::from_secs(5),
            |screen| {
                let text = screen.contents();
                (!text.contains("Offload jobs") && !text.contains("Offload unavailable"))
                    .then_some(())
            },
        );
    }

    #[track_caller]
    fn click_top(&mut self, title: &str) {
        let row = Self::top_row(self.screen.screen());
        let (left, _) = row
            .split_once(title)
            .unwrap_or_else(|| panic!("{title:?} absent: {row}"));
        let x = left.width() + 1;
        self.send(format!("\x1b[<0;{x};1M\x1b[<0;{x};1m").as_bytes());
    }

    #[track_caller]
    fn click_offload_job(&mut self, label: &str, action: &str) {
        let (x, y) = self.wait_for_frame(b"", label, Duration::from_secs(5), |screen| {
            screen
                .rows(0, screen.size().1)
                .enumerate()
                .skip_while(|(_, line)| !line.contains("Offload jobs"))
                .skip(1)
                .take_while(|(_, line)| !["🮆🮆🮆", "▁▁▁", "▔▔▔"].iter().any(|cap| line.contains(cap)))
                .find_map(|(row, line)| {
                    let (left, rest) = line.split_once(label)?;
                    rest.contains(action).then(|| (left.width() + 1, row + 1))
                })
        });
        self.send(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
    }

    #[track_caller]
    fn click_text(&mut self, label: &str) {
        let (x, y) = self.wait_for_frame(b"", label, Duration::from_secs(5), |screen| {
            screen
                .rows(0, screen.size().1)
                .enumerate()
                .find_map(|(row, line)| {
                    line.split_once(label)
                        .map(|(left, _)| (left.width() + 1, row + 1))
                })
        });
        self.send(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
    }

    #[track_caller]
    fn click_chat_menu(&mut self, title: &str) {
        let screen = self.screen.screen();
        let (row, x) = screen
            .rows(0, screen.size().1)
            .enumerate()
            .skip_while(|(_, line)| !line.contains("Filter chats by device"))
            .skip(1)
            .find_map(|(row, line)| {
                let (left, _) = line.split_once(title)?;
                (title == "this device" || !line.contains("this device"))
                    .then(|| (row + 1, left.width() + 1))
            })
            .unwrap_or_else(|| panic!("{title:?} absent: {}", screen.contents()));
        self.send(format!("\x1b[<0;{x};{row}M\x1b[<0;{x};{row}m").as_bytes());
    }

    fn resize(&mut self, cols: u16) {
        self.resize_to(self.screen.screen().size().0, cols);
    }

    fn resize_to(&mut self, rows: u16, cols: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        self.screen.screen_mut().set_size(rows, cols);
    }

    fn confirm_exit(mut self, input: &[u8], prompt: &str) {
        self.drive(input, prompt);
        self.send(b"y");
        let deadline = Instant::now() + Duration::from_secs(5);
        let child = self.child.as_mut().unwrap();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                self.child = None;
                return;
            }
            assert!(Instant::now() < deadline, "Crit failed to exit");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn seed_local_chat(profile: &Profile, project: &str) {
    fs::create_dir_all(profile.config.join("crit")).unwrap();
    seed_idle_claude(
        profile,
        &profile.home.join(project),
        Some("0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e11"),
    );
    let workspace = profile.state.join("crit/workspace.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&workspace).unwrap()).unwrap();
    saved["projects"][0]["workspaces"][0]["selected"] = json!(1);
    fs::write(&workspace, saved.to_string()).unwrap();
}

#[test]
fn offload_lists_the_local_chat_and_explains_when_no_device_is_paired() {
    let temp = tempfile::tempdir().unwrap();
    let local = Profile::new(temp.path(), "local");
    seed_local_chat(&local, "local-project");
    fs::write(local.config.join("crit/device-name"), "MacBook\n").unwrap();

    let mut window = Window::open(&local);
    window.drive(b"", "LOCAL_SHELL>");
    assert!(!Window::top_row(window.screen.screen()).contains("All ▾"));
    let picker = window.drive(b"\x1bOQ", "Pair a device");
    assert!(
        picker.contains("Offload jobs")
            && picker
                .lines()
                .any(|row| row.contains("claude · local-project") && row.contains("MacBook")),
        "{picker}"
    );
    window.drive(b"\x1bOQprintf local-%s ready\r", "local-ready");
}

#[test]
fn offload_project_sync_switch_works_without_an_agent_or_a_git_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let local = Profile::new(temp.path(), "local");
    let other = Profile::new(temp.path(), "other");
    local.ok(&["init"]);
    other.ok(&["init"]);
    pair(&other, &local, "Desktop", "MacBook");
    Window::seed(&local, "fairy", "shell");
    let mut window = Window::open(&local);
    window.drive(b"", "LOCAL_SHELL>");
    let picker = window.drive(b"\x1bOQ", "s Auto-sync Off");
    assert!(picker.contains("fairy"), "{picker}");
    window.drive(b"s", "Auto-sync On");
    window.close_offload();
    window.drive(b"\x1bOQ", "Auto-sync On");
    window.click_text("Auto-sync On");
    window.drive(b"", "Auto-sync Off");
    window.close_offload();
    window.drive(b"\x1bOQ", "Auto-sync Off");
    assert!(!local.home.join("fairy/.git").exists());
}

#[test]
fn offload_empty_state_updates_when_devices_pair_without_agent_jobs() {
    let temp = tempfile::tempdir().unwrap();
    let local = Profile::new(temp.path(), "local");
    local.ok(&["init"]);
    Window::seed(&local, "local-project", "shell");
    let mut window = Window::open(&local);
    window.drive(b"", "LOCAL_SHELL>");
    window.drive(b"\x1bOQ", "Pair a device to offload a chat.");

    let linux = Profile::new(temp.path(), "linux");
    let workbox = Profile::new(temp.path(), "workbox");
    linux.ok(&["init"]);
    workbox.ok(&["init", "--work"]);
    pair(&linux, &local, "MacBook", "Linux");
    pair(&local, &workbox, "Workbox", "MacBook");
    window.drive_within(b"", "No reported jobs", Duration::from_secs(10));
    window.close_offload();
    window.drive(
        b"\x1b[112;6uFilter chats by device\r",
        "Filter chats by device",
    );
    let peers = window.drive(b"", "Workbox");
    assert!(
        peers.contains("Linux") && peers.contains("offline"),
        "{peers}"
    );
}

#[test]
fn linked_windows_separate_personal_and_work_jobs_and_restore_the_same_crit_id() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let workbox = Profile::new(temp.path(), "workbox");
    let mac = Profile::new(temp.path(), "mac");
    linux.ok(&["init"]);
    workbox.ok(&["init", "--work"]);
    mac.ok(&["init"]);
    pair(&mac, &linux, "Linux", "Mac");
    pair(&mac, &workbox, "Workbox", "Mac");
    Window::seed(&linux, "linux-project", "claude");
    Window::seed(&workbox, "work-project", "opencode");
    seed_local_chat(&mac, "mac-project");

    let mut linux_window = Window::open(&linux);
    linux_window.drive(b"", "claude pane ready");
    let mut work_window = Window::open(&workbox);
    work_window.drive(b"", "opencode pane ready");
    let mut mac_window = Window::open(&mac);
    mac_window.drive(b"", "LOCAL_SHELL>");
    await_status(&mac, "Linux · running");
    await_status(&mac, "Workbox · running");
    mac_window.drive(b"\x1bOQ", "claude · mac-project");
    let jobs = mac_window.drive(b"", "opencode · work-project");
    assert!(
        jobs.lines()
            .any(|row| row.contains("claude · linux-project") && row.contains("Linux"))
            && jobs.contains("Offload here"),
        "{jobs}"
    );
    mac_window.click_offload_job("opencode · work-project", "Status only");
    mac_window.offload_unavailable(b"", "Status only");

    await_status(&workbox, "Mac · idle");
    work_window.drive(b"\x1bOQ", "claude · mac-project");
    work_window.click_offload_job("claude · mac-project", "Status only");
    work_window.offload_unavailable(b"", "Status only");
    work_window.close_offload();

    let read_linux_id = |state: &str| {
        let row = format!("Linux · {state}");
        let status = await_status(&mac, &row);
        status
            .lines()
            .find(|line| line.contains(&row))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    };
    let id = read_linux_id("running");
    linux_window.confirm_exit(b"\x1b[21~", "Exit Crit");
    mac_window.wait_for_frame(
        b"",
        "stopped chat stays listed with its state",
        Duration::from_secs(10),
        |screen| {
            let text = screen.contents();
            (text.contains("Offload jobs")
                && text.lines().any(|line| {
                    line.contains("claude · linux-project") && line.contains("Stopped")
                }))
            .then_some(())
        },
    );
    assert_eq!(read_linux_id("stopped"), id);
    let mut linux_window = Window::open(&linux);
    linux_window.drive(b"", "claude pane ready");
    mac_window.wait_for_frame(
        b"",
        "restored job is running",
        Duration::from_secs(10),
        |screen| {
            screen
                .contents()
                .lines()
                .any(|line| line.contains("claude · linux-project") && line.contains("Running"))
                .then_some(())
        },
    );
    assert_eq!(read_linux_id("running"), id);
    mac_window.close_offload();
    mac_window.drive(b"printf 'same local pane\\n'\r", "\n  same local pane");

    linux_window.confirm_exit(b"\x1b[119;6u", "End the focused session?");
    wait_status(
        &mac,
        "closed job disappears without a stopped row",
        |status| status.contains("Linux (personal): connected") && !status.contains(&id),
    );
}

fn refused(profile: &Profile, request: Value) -> Vec<u8> {
    let mut child = profile
        .command()
        .arg("serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert_eq!(output.stdout, b"{\"type\":\"refused\"}\n");
    output.stderr
}

#[test]
fn closing_a_terminal_request_wakes_the_server_waiting_for_its_socket() {
    let temp = tempfile::tempdir().unwrap();
    let host = Profile::new(temp.path(), "host");
    let viewer = Profile::new(temp.path(), "viewer");
    host.ok(&["init"]);
    viewer.ok(&["init"]);
    pair(&viewer, &host, "Host", "Viewer");
    let peer = &host.config()["peers"][0];
    let request = json!({
        "type": "terminal", "version": 1, "device": peer["device"],
        "key": peer["key"], "stream": LINUX_JOB,
    });
    let mut server = host
        .command()
        .arg("serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    writeln!(server.stdin.take().unwrap(), "{request}").unwrap();
    let output = server.wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["type"], "failed");
    assert_eq!(reply["reason"], "the terminal connection closed");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn link_serve_refusals_leave_no_status_or_new_peer() {
    let temp = tempfile::tempdir().unwrap();
    let local = Profile::new(temp.path(), "local");
    let known = Profile::new(temp.path(), "known");
    let hello = json!({"type":"hello", "version":1,"device":LINUX_JOB,"key":"0".repeat(64)});
    let diagnostic = refused(&local, hello.clone());
    assert!(!local.state.exists() && !local.config.exists());
    local.ok(&["init"]);
    known.ok(&["init"]);
    assert_eq!(refused(&local, hello), diagnostic);
    assert_eq!(
        refused(&local, json!({"type":"jobs","jobs":[]})),
        diagnostic
    );

    let (used, _) = pair(&known, &local, "Local", "Known");
    let known_id = known.config()["device"].clone();
    let before = fs::read(local.config_path()).unwrap();
    let expired = local.ok(&["invite", "Expired"]).trim().to_owned();
    let invites_path = local.state_dir().join("invites.json");
    let mut invites: Value = serde_json::from_slice(&fs::read(&invites_path).unwrap()).unwrap();
    invites[0]["expires_ms"] = json!(0);
    fs::write(invites_path, invites.to_string()).unwrap();
    for message in [
        json!({"type":"hello", "version":1,"device":known_id,"key":"0".repeat(64)}),
        json!({"type":"pair", "version":1,"device":WORK_JOB,"work":false,"code":used}),
        json!({"type":"pair", "version":1,"device":WORK_JOB,"work":false,"code":expired}),
    ] {
        assert_eq!(refused(&local, message), diagnostic);
    }
    assert_eq!(fs::read(local.config_path()).unwrap(), before);
    assert!(!local.state_dir().join("peers").exists());
}

/// Where Claude Code keeps the chats of the agent that runs in `cwd`.
fn claude_chats(profile: &Profile, cwd: &Path) -> PathBuf {
    let folder: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    profile.home.join(".claude/projects").join(folder)
}

/// The stand-in answers input using its own host and a process-local turn counter.
/// An optional restored chat lets the move test exercise a real on-disk transcript.
fn seed_idle_claude(profile: &Profile, project: &Path, chat: Option<&str>) {
    Window::seed(profile, project, "claude");
    let path = profile.home.join("bin/claude");
    fs::write(
        &path,
        r#"#!/bin/sh
case "$1" in --version) echo 2.0.0; exit 0;; esac
# Record the chat identity, not platform-specific integration hooks.
identity=fresh
while [ "$#" -gt 0 ]; do
    if [ "$1" = --resume ]; then identity="resume $2"; break; fi
    shift
done
printf '%s\n' "$identity" >> "$HOME/claude-launches"
host=${HOME##*/}
turn=0
printf '\033]7501;state=idle\007claude ready on %s\n' "$host"
if [ -f note.txt ]; then
    IFS= read -r note < note.txt
    printf 'checkout note: %s\n' "$note"
fi
while IFS= read -r input; do
    turn=$((turn + 1))
    printf '%s reply #%d: %s\n' "$host" "$turn" "$input"
done
"#,
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = profile.state.join("crit/workspace.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&workspace).unwrap()).unwrap();
    let sessions = &mut saved["projects"][0]["workspaces"][0]["sessions"];
    *sessions = match chat {
        Some(chat) => json!([{"kind":"claude", "resume":chat}, {"kind":"shell"}]),
        None => json!([{"kind":"shell"}]),
    };
    fs::write(&workspace, saved.to_string()).unwrap();
    let Some(chat) = chat else { return };
    let chats = claude_chats(profile, project);
    fs::create_dir_all(&chats).unwrap();
    let turn = json!({
        "type":"user", "sessionId":chat, "cwd":project, "uuid":chat,
        "message":{"role":"user", "content":format!("read {}/note.txt", project.display())},
    });
    fs::write(chats.join(format!("{chat}.jsonl")), format!("{turn}\n")).unwrap();
}

/// The first turn of the chat `chat` as Claude Code would find it for an agent in `cwd`.
fn claude_turn(profile: &Profile, cwd: &Path, chat: &str) -> Value {
    let path = claude_chats(profile, cwd).join(format!("{chat}.jsonl"));
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(text.lines().next().unwrap()).unwrap()
}

#[track_caller]
fn eventually(description: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !holds() {
        assert!(Instant::now() < deadline, "{description}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn linked_checkouts(linux: &Profile, mac: &Profile) -> (PathBuf, PathBuf) {
    linux.ok(&["init"]);
    mac.ok(&["init"]);
    pair(mac, linux, "Linux", "Mac");

    let linux_checkout = linux.home.join("development/crit");
    fs::create_dir_all(&linux_checkout).unwrap();
    git(&linux_checkout, &["init", "-q", "-b", "main"]);
    git(
        &linux_checkout,
        &["commit", "-q", "--allow-empty", "-m", "initial"],
    );
    fs::create_dir_all(mac.home.join("code")).unwrap();
    git(
        &mac.home.join("code"),
        &["clone", "-q", "../../linux/development/crit", "crit"],
    );
    let linux_checkout = linux_checkout.canonicalize().unwrap();
    let mac_checkout = mac.home.join("code/crit").canonicalize().unwrap();
    linux.ok(&["project", linux_checkout.to_str().unwrap()]);
    mac.ok(&["project", mac_checkout.to_str().unwrap()]);
    (linux_checkout, mac_checkout)
}

#[test]
fn auto_sync_requires_matching_opt_ins_and_does_not_link_ineligible_projects() {
    let temp = tempfile::tempdir().unwrap();
    let desktop = Profile::new(temp.path(), "linux");
    let laptop = Profile::new(temp.path(), "mac");
    desktop.ok(&["init"]);
    laptop.ok(&["init"]);
    pair(&laptop, &desktop, "Desktop", "Laptop");
    let notes = desktop.home.join("notes");
    let nested = notes.join("nested");
    fs::create_dir_all(&nested).unwrap();
    assert!(
        !desktop
            .run(&["project", "--sync", desktop.home.to_str().unwrap()])
            .status
            .success()
    );
    desktop.ok(&["project", "--sync", notes.to_str().unwrap()]);
    git(&nested, &["init", "-q", "-b", "main"]);
    git(&nested, &["commit", "-q", "--allow-empty", "-m", "first"]);
    assert!(
        !desktop
            .run(&["project", "--sync", nested.to_str().unwrap()])
            .status
            .success()
    );
    assert!(desktop.config().get("projects").is_none());
    desktop.ok(&["project", "--no-sync", notes.to_str().unwrap()]);
    desktop.ok(&["project", "--work", nested.to_str().unwrap()]);
    assert!(
        !desktop
            .run(&["project", "--sync", notes.to_str().unwrap()])
            .status
            .success()
    );
    assert!(
        !desktop
            .run(&["project", "--sync", nested.to_str().unwrap()])
            .status
            .success()
    );
    assert!(!desktop.ok(&["status"]).contains("Auto-sync"));
}

#[test]
fn auto_sync_uses_one_paired_route_for_both_directions_and_preserves_conflicts() {
    let temp = tempfile::tempdir().unwrap();
    let desktop = Profile::new(temp.path(), "linux");
    let laptop = Profile::new(temp.path(), "mac");
    let (repo, clone) = linked_checkouts(&desktop, &laptop);
    let left = desktop.home.join("development/notes");
    let right = laptop.home.join("code/notes");
    for (profile, plain, git) in [(&desktop, &left, &repo), (&laptop, &right, &clone)] {
        fs::create_dir_all(plain).unwrap();
        for path in [plain, git] {
            profile.ok(&["project", "--sync", path.to_str().unwrap()]);
        }
    }
    fs::write(left.join("shared"), "old").unwrap();
    fs::write(right.join("new"), vec![42; 100_000]).unwrap();
    fs::write(left.join(".env"), "secret").unwrap();
    fs::write(left.join("different"), "left").unwrap();
    fs::write(right.join("different"), "right").unwrap();
    // A same-named folder on an otherwise paired machine stays private until
    // that machine enables this specific project too.
    let only = laptop.home.join("code/only-one");
    let unselected = desktop.home.join("development/only-one");
    fs::create_dir_all(&only).unwrap();
    fs::create_dir_all(&unselected).unwrap();
    fs::write(unselected.join("private"), "stay here").unwrap();
    laptop.ok(&["project", "--sync", only.to_str().unwrap()]);
    fs::write(repo.join("file"), "committed").unwrap();
    git(&repo, &["add", "file"]);
    git(&repo, &["commit", "-qm", "unpublished"]);
    fs::write(repo.join("file"), "unsaved to Git").unwrap();
    // A new laptop file outside the incoming paths survives the fast-forward
    // and travels back to the desktop in the very same round.
    fs::write(clone.join("notes.txt"), "laptop draft").unwrap();
    Window::seed(&laptop, &clone, "shell");
    let mut window = Window::open(&laptop);
    window.drive(b"", "LOCAL_SHELL>");
    eventually("both projects complete a round", || {
        let status = laptop.ok(&["status"]);
        status.contains("1 conflict") && status.contains("In sync")
    });
    assert_eq!(
        git_output(&repo, &["rev-parse", "HEAD"]),
        git_output(&clone, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        fs::read_to_string(clone.join("file")).unwrap(),
        "unsaved to Git"
    );
    for checkout in [&repo, &clone] {
        assert_eq!(
            fs::read_to_string(checkout.join("notes.txt")).unwrap(),
            "laptop draft"
        );
        assert!(git_output(checkout, &["diff", "--cached", "--name-only"]).is_empty());
    }
    assert_eq!(fs::read(left.join("new")).unwrap(), vec![42; 100_000]);
    assert_eq!(fs::read_to_string(right.join("shared")).unwrap(), "old");
    assert!(!right.join(".env").exists() && !right.join(".git").exists());
    assert!(!only.join("private").exists());
    assert_eq!(fs::read_to_string(left.join("different")).unwrap(), "left");
    assert_eq!(
        fs::read_to_string(right.join("different")).unwrap(),
        "right"
    );
    drop(window);

    // On reconnect compare against the established baseline, never timestamps.
    fs::write(right.join("shared"), "changed on laptop").unwrap();
    fs::remove_file(left.join("new")).unwrap();
    fs::write(clone.join("file"), "laptop edit").unwrap();
    fs::write(repo.join("file"), "desktop edit").unwrap();
    let mut window = Window::open(&laptop);
    window.drive(b"", "LOCAL_SHELL>");
    eventually(
        "one-sided edits arrive and conflicting edits stay put",
        || {
            let status = laptop.ok(&["status"]);
            status.contains("2 conflicts") && status.contains("1 conflict")
        },
    );
    assert_eq!(
        fs::read_to_string(left.join("shared")).unwrap(),
        "changed on laptop"
    );
    assert!(!left.join("new").exists() && right.join("new").exists());
    assert_eq!(
        fs::read_to_string(repo.join("file")).unwrap(),
        "desktop edit"
    );
    assert_eq!(
        fs::read_to_string(clone.join("file")).unwrap(),
        "laptop edit"
    );
    laptop.ok(&["project", "--no-sync", right.to_str().unwrap()]);
    assert!(!laptop.ok(&["status"]).contains("code/notes"));
    desktop.ok(&["project", "--remove", repo.to_str().unwrap()]);
    assert!(!desktop.ok(&["status"]).contains(repo.to_str().unwrap()));
}

fn launches(profile: &Profile) -> Vec<String> {
    let text = fs::read_to_string(profile.home.join("claude-launches")).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

#[test]
fn paired_devices_with_routes_in_both_directions_can_view_each_others_chats() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    linux.ok(&["init"]);
    mac.ok(&["init"]);
    pair(&mac, &linux, "Linux", "Mac");
    // The saved routes after each login has run link connect to the other login.
    let mut serve_on_mac = mac.argv();
    serve_on_mac.push("serve".into());
    let mut config = linux.config();
    config["peers"][0]["command"] = json!(serve_on_mac);
    fs::write(linux.config_path(), config.to_string()).unwrap();
    let chat = "0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e11";
    seed_idle_claude(&linux, &linux.home.join("one"), Some(chat));
    seed_idle_claude(&mac, &mac.home.join("two"), Some(chat));

    let mut owner = Window::open(&linux);
    owner.drive(b"", "claude ready on linux");
    let mut other = Window::open(&mac);
    other.drive(b"", "claude ready on mac");
    let patience = Duration::from_secs(15);
    other.drive_within(b"", "Linux: one", patience);
    other.click_top("Linux: one");
    other.drive_within(b"", "claude ready on linux", patience);
    other.drive(b"from-mac\r", "linux reply #1: from-mac");
    owner.drive_within(b"", "Mac: two", patience);
    owner.click_top("Mac: two");
    owner.drive_within(b"", "claude ready on mac", patience);
    owner.drive(b"from-linux\r", "mac reply #1: from-linux");
    assert_eq!(launches(&linux).len(), 1);
    assert_eq!(launches(&mac).len(), 1);
}

#[test]
fn refusing_an_opencode_move_preserves_its_process_and_unsubmitted_input() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    let (source, destination) = linked_checkouts(&linux, &mac);
    Window::seed(&linux, &source, "opencode");
    Window::seed(&mac, &destination, "opencode");
    let agent = linux.home.join("bin/opencode");
    fs::write(&agent, r#"#!/bin/sh
case "$1" in
    --version) echo 2.0.0; exit 0 ;;
    api) echo '{"data":[{"id":"ses_fixture","location":{"directory":"/fixture"},"time":{"updated":1}}]}'; exit 0 ;;
esac
echo $$ >> "$HOME/open-launches"
printf '\033]7501;state=idle\007OpenCode ready in process %s\n' "$$"
while IFS= read -r text; do printf 'process %s received [%s]\n' "$$" "$text"; done
"#).unwrap();
    let workspace = linux.state.join("crit/workspace.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&workspace).unwrap()).unwrap();
    saved["projects"][0]["workspaces"][0]["sessions"] =
        json!([{"kind":"opencode","resume":"ses_fixture"},{"kind":"shell"}]);
    fs::write(workspace, saved.to_string()).unwrap();
    let mut owner = Window::open(&linux);
    owner.drive(b"", "OpenCode ready");
    let process = fs::read_to_string(linux.home.join("open-launches")).unwrap();
    let mut other = Window::open(&mac);
    other.drive(b"", "opencode pane ready");
    await_status(&mac, "Linux · idle");
    await_status(&linux, &format!("  Mac: {}", destination.display()));

    owner.drive(b"unfinished", "unfinished");
    owner.drive(b"\x1bOQ", "OpenCode chats cannot be moved yet");
    owner.offload_unavailable(b"\r", "OpenCode chats cannot be moved yet");
    owner.close_offload();
    let patience = Duration::from_secs(20);
    other.drive(b"\x1bOQ", "Offload here");
    other.drive(b"\x1b[F\r", "Move this job from Linux to this device?");
    other.drive_within(b"y", "OpenCode chats cannot be moved yet", patience);
    owner.drive(
        b" draft\r",
        &format!("process {} received [unfinished draft]", process.trim()),
    );
    assert_eq!(
        fs::read_to_string(linux.home.join("open-launches")).unwrap(),
        process
    );

    // Starting a fresh OpenCode on the peer still gives the requester an interactive view.
    other.drive(b"\r", "opencode pane ready");
    other.drive(b"\x1b[116;6u", "Linux · its checkout as it is");
    other.drive(b"\x1b[A\x1b[A", "▎ Linux · its checkout as it is");
    other.drive_within(b"\r", "OpenCode ready", patience);
    other.drive(b"new chat\r", "received [new chat]");
    assert_eq!(
        fs::read_to_string(linux.home.join("open-launches"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn clicking_a_disconnected_viewer_retries_in_the_same_tab() {
    let temp = tempfile::tempdir().unwrap();
    let mac = Profile::new(temp.path(), "mac");
    let linux = Profile::new(temp.path(), "linux");
    mac.ok(&["init"]);
    linux.ok(&["init"]);
    pair(&mac, &linux, "Linux", "Mac");
    Window::seed(&mac, "local", "shell");
    seed_idle_claude(
        &linux,
        &linux.home.join("crit"),
        Some("0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e11"),
    );

    // Keep the status connection live while individual viewer connections fail.
    let transport = temp.path().join("transport");
    let refusal = transport.with_extension("refusal");
    fs::write(
        &transport,
        r#"#!/bin/sh
if [ -f "$0.refusal" ]; then
    IFS= read -r request
    IFS= read -r reason < "$0.refusal"
    printf '{"type":"failed","reason":"%s"}\n' "$reason"
    exit
fi
exec /usr/bin/env "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&transport, fs::Permissions::from_mode(0o700)).unwrap();
    let mut config = mac.config();
    config["peers"][0]["command"][0] = json!(transport);
    fs::write(mac.config_path(), config.to_string()).unwrap();

    let binary = temp.path().join("crit");
    fs::copy(CRIT, &binary).unwrap();
    let mut host = Window::open_binary(&linux, 25, 160, &binary, &[]);
    host.drive(b"", "claude ready on linux");
    // An update can replace the installed executable while the Linux host runs.
    #[cfg(target_os = "linux")]
    fs::remove_file(&binary).unwrap();
    let mut viewer = Window::open(&mac);
    let patience = Duration::from_secs(10);
    viewer.drive_within(b"", "Linux: crit", patience);
    for (tab, reason) in [
        (Some("Linux: crit"), "first refusal"),
        (Some("crit @ Linux"), "second refusal"),
        (None, "retry by key"),
    ] {
        fs::write(&refusal, format!("{reason}\n")).unwrap();
        if let Some(tab) = tab {
            viewer.click_top(tab);
        } else {
            viewer.send(b"r");
        }
        let top = viewer.wait_for_frame(b"", reason, patience, |screen| {
            let text = screen.contents();
            (text.contains(reason)
                && text.contains("r Reconnect")
                && text.contains("x Close view")
                && !text.contains("Enter dismiss"))
            .then(|| Window::top_row(screen))
        });
        assert_eq!(top.matches("crit @ Linux").count(), 1, "{top}");
        assert!(!top.contains("Linux: crit"), "{top}");
    }
    viewer.drive(b"x", "LOCAL_SHELL>");
    fs::remove_file(refusal).unwrap();
    viewer.click_top("All ▾");
    viewer.drive(b"", "Filter chats by device");
    viewer.click_chat_menu("Linux");
    viewer.drive(b"", "Linux ▾");
    viewer.click_top("crit");
    viewer.drive_within(b"", "claude ready on linux", patience);
    viewer.drive(b"connected\r", "linux reply #1: connected");
    viewer.click_top("Linux ▾");
    viewer.drive(b"", "Filter chats by device");
    viewer.click_chat_menu("All devices");
    viewer.drive(b"", "All ▾");
    viewer.click_top("crit @ Linux");
    viewer.drive(b"still here\r", "linux reply #2: still here");
    assert_eq!(
        Window::top_row(viewer.screen.screen())
            .matches("crit @ Linux")
            .count(),
        1
    );
    // Even a confirmation opened while connected cannot end a chat after unpairing.
    viewer.drive(b"\x1b[113;6u", "End this chat on Linux?");
    mac.ok(&["unpair", "Linux"]);
    viewer.wait_for_frame(b"y", "close refused after unpairing", patience, |screen| {
        let text = screen.contents();
        (text.contains("no longer paired") || text.contains("connection to Linux ended"))
            .then_some(())
    });
    host.drive(b"still on host\r", "linux reply #3: still on host");
    assert_eq!(launches(&linux).len(), 1);
}

#[test]
fn a_chat_closed_on_its_host_disappears_from_the_viewing_window() {
    let temp = tempfile::tempdir().unwrap();
    let mac = Profile::new(temp.path(), "mac");
    let workbox = Profile::new(temp.path(), "workbox");
    mac.ok(&["init"]);
    workbox.ok(&["init"]);
    pair(&mac, &workbox, "Workbox", "MacBook");
    Window::seed(&mac, "local", "shell");
    Window::seed(&workbox, "writers", "claude");
    fs::write(mac.config.join("crit/device-name"), "MacBook\n").unwrap();
    let mut host = Window::open(&workbox);
    let mut viewer = Window::open(&mac);
    let patience = Duration::from_secs(12);
    let attach = |viewer: &mut Window| {
        viewer.drive_within(b"", "Workbox: writers", patience);
        viewer.click_top("Workbox: writers");
        let text = viewer.drive_within(b"", "claude pane ready", patience);
        assert!(
            text.contains("UI: MacBook") && text.contains("writers @ Workbox"),
            "{text}"
        );
    };
    let gone = |viewer: &mut Window| {
        viewer.wait_for_frame(b"", "only the local tab and prompt", patience, |screen| {
            let text = screen.contents();
            let row = Window::top_row(screen);
            (text.contains("LOCAL_SHELL>")
                && !row.contains("writers")
                && !text.contains("Close view")
                && !text.contains("Enter dismiss"))
            .then_some(())
        });
    };
    host.drive(b"", "claude pane ready");
    attach(&mut viewer);
    // A whole host window closing publishes a stopped row. The selected view gives way.
    host.confirm_exit(b"\x1b[21~", "Exit Crit");
    gone(&mut viewer);
    viewer.drive(b"printf 'focus stayed here\\n'\r", "\n  focus stayed here");

    // Restoring the job advertises it again. Closing that pane explicitly removes its row
    // entirely, including an open viewer that was left in the background.
    let mut host = Window::open(&workbox);
    host.drive(b"", "claude pane ready");
    attach(&mut viewer);
    viewer.click_top("local");
    viewer.drive(b"", "focus stayed here");
    host.confirm_exit(b"\x1b[119;6u", "End the focused session?");
    gone(&mut viewer);
    viewer.drive(b"printf 'same session\\n'\r", "\n  same session");
}

#[test]
fn top_row_opens_named_chats_without_relaunching_or_moving_jobs() {
    let temp = tempfile::tempdir().unwrap();
    let mac = Profile::new(temp.path(), "mac");
    let linux = Profile::new(temp.path(), "linux");
    let work = Profile::new(temp.path(), "workbox");
    mac.ok(&["init"]);
    linux.ok(&["init"]);
    work.ok(&["init", "--work"]);
    pair(&mac, &linux, "Linux", "Mac");
    pair(&mac, &work, "Workbox", "Mac");
    for (profile, name) in [
        (&mac, "Local Build"),
        (&linux, "Build API"),
        (&work, "Audit"),
    ] {
        seed_idle_claude(
            profile,
            &profile.home.join("project"),
            Some("0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e11"),
        );
        let workspace = profile.state.join("crit/workspace.json");
        let mut saved: Value = serde_json::from_slice(&fs::read(&workspace).unwrap()).unwrap();
        saved["projects"][0]["workspaces"][0]["sessions"][0]["label"] = json!(name);
        if profile.home == linux.home {
            saved["projects"][0]["workspaces"][0]["sessions"][0]["job"] = json!(LINUX_JOB);
            saved["projects"][0]["workspaces"][0]["sessions"]
                .as_array_mut()
                .unwrap()
                .push(json!({
                    "kind": "claude",
                    "resume": "0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e12",
                    "job": "10000000000000000000000000000001",
                    "label": "Release notes",
                }));
        }
        fs::write(workspace, saved.to_string()).unwrap();
    }

    let mut linux_host = Window::open(&linux);
    linux_host.drive(b"", "claude ready on linux");
    let mut work_host = Window::open(&work);
    work_host.drive(b"", "claude ready on workbox");
    let mut viewer = Window::open(&mac);
    viewer.drive(b"", "claude ready on mac");
    let patience = Duration::from_secs(10);
    let remote_title = "Linux: Build API";
    let work_title = "Workbox [Work]: Audit";
    let unopened = "Release notes";
    let top_with = |viewer: &mut Window, marker: &str| {
        viewer.wait_for_frame(b"", marker, patience, |screen| {
            let top = Window::top_row(screen);
            top.contains(marker).then_some(top)
        })
    };
    let top = viewer.wait_for_frame(b"", "named chats on the main row", patience, |screen| {
        let top = Window::top_row(screen);
        (top.contains(remote_title) && top.contains(work_title) && top.contains(unopened))
            .then_some(top)
    });
    assert_eq!(top.matches("Local Build").count(), 1, "{top}");
    assert_eq!(top.matches("Linux:").count(), 1, "{top}");
    assert!(top.starts_with(" » All ▾"), "{top}");
    assert!(top.find("Local Build") < top.find(remote_title), "{top}");

    let hosts = [&mac, &linux, &work];
    let before = hosts.map(launches);
    // The button beside the filter is not part of it: two clicks show and hide the sidebar.
    viewer.send(b"\x1b[<0;1;1M\x1b[<0;1;1m");
    viewer.drive(b"", "by project");
    viewer.send(b"\x1b[<0;1;1M\x1b[<0;1;1m");
    // The tabs slide back to where they were.
    viewer.wait_for_frame(b"", "the tabs in place", patience, |screen| {
        (Window::top_row(screen) == top).then_some(())
    });
    viewer.click_top(remote_title);
    viewer.drive_within(b"", "claude ready on linux", patience);
    viewer.drive(b"first\r", "linux reply #1: first");
    let top = Window::top_row(viewer.screen.screen());
    assert!(!top.contains(remote_title), "{top}");
    assert_eq!(top.matches("Build API @ Linux").count(), 1, "{top}");
    assert!(!top.contains("project · "), "{top}");
    viewer.click_top("Local Build");
    viewer.drive(b"", "claude ready on mac");
    viewer.click_top("Build API @ Linux");
    viewer.drive(b"reselected\r", "linux reply #2: reselected");

    viewer.click_top("All ▾");
    viewer.drive(b"", "Filter chats by device");
    viewer.click_chat_menu("Linux");
    let top = top_with(&mut viewer, "Linux ▾");
    assert_eq!(top.matches("Build API").count(), 1, "{top}");
    assert_eq!(top.matches(unopened).count(), 1, "{top}");
    for absent in ["Local Build", "Audit", "@ Linux"] {
        assert!(!top.contains(absent), "{top}");
    }
    viewer.drive(b"linux-filter\r", "linux reply #3: linux-filter");

    viewer.resize(30);
    let overflow = viewer.wait_for_frame(b"", "only Linux chat overflow", patience, |screen| {
        let top = Window::top_row(screen);
        if !top.contains("Linux ▾") {
            return None;
        }
        ["+1", "+2"].into_iter().find(|marker| top.contains(marker))
    });
    viewer.click_top(overflow);
    let jobs = viewer.drive(b"", "Chats on this device");
    assert!(jobs.contains("Build API"), "{jobs}");
    assert!(jobs.contains(unopened), "{jobs}");
    assert!(!jobs.contains("Audit"), "{jobs}");
    viewer.send(b"\x1b");
    viewer.resize(160);
    top_with(&mut viewer, unopened);

    viewer.click_top("Linux ▾");
    viewer.drive(b"", "Filter chats by device");
    viewer.click_chat_menu("Workbox");
    let top = top_with(&mut viewer, "Workbox ▾");
    assert_eq!(top.matches("Audit").count(), 1, "{top}");
    assert!(!top.contains("Build"), "{top}");
    viewer.click_top("Audit");
    viewer.drive(b"", "Chat and terminal stay on the execution host");
    viewer.drive(b"\rwork-filter\r", "linux reply #4: work-filter");

    viewer.click_top("Workbox ▾");
    viewer.drive(b"", "Filter chats by device");
    viewer.click_chat_menu("this device");
    let top = top_with(&mut viewer, "Local Build");
    assert_eq!(top.matches("Local Build").count(), 1, "{top}");
    assert!(!top.contains("Build API"), "{top}");
    assert!(!top.contains("Audit"), "{top}");
    viewer.drive(b"local-filter\r", "linux reply #5: local-filter");

    // Refresh the live Linux catalog while the filter is active, not just the layout.
    viewer.drive(b"\x1b[112;6uFilter chats by device\r", "All devices");
    viewer.click_chat_menu("Linux");
    top_with(&mut viewer, "Linux ▾");
    linux_host.wait_for_frame(b"", unopened, patience, |screen| {
        Window::top_row(screen).contains(unopened).then_some(())
    });
    linux_host.click_top(unopened);
    linux_host.drive(b"\x1b[119;6u", "End the focused session?");
    linux_host.send(b"y");
    viewer.wait_for_frame(b"", "refreshed Linux-only row", patience, |screen| {
        let top = Window::top_row(screen);
        (top.contains("Linux ▾") && top.contains("Build API") && !top.contains(unopened))
            .then_some(())
    });

    viewer.click_top("Linux ▾");
    viewer.drive(b"", "Filter chats by device");
    viewer.drive(b"\x1b[H", "▎ All devices");
    viewer.click_chat_menu("Enter select");
    let top = top_with(&mut viewer, "All ▾");
    assert_eq!(top.matches("Build API @ Linux").count(), 1, "{top}");
    assert_eq!(top.matches("Local Build").count(), 1, "{top}");
    assert!(top.contains(work_title), "{top}");
    viewer.drive(b"\x1b[119;6u", "End this chat on Linux?");
    viewer.drive(b"nstill attached\r", "linux reply #6: still attached");
    viewer.click_top("Local Build");
    viewer.drive(b"", "claude ready on mac");

    viewer.click_top(work_title);
    viewer.drive(b"", "Chat and terminal stay on the execution host");
    viewer.drive(b"\rprotected\r", "mac reply #1: protected");
    work_host.drive(b"still-running\r", "workbox reply #1: still-running");

    viewer.resize(36);
    let overflow =
        viewer.wait_for_frame(b"", "chat overflow on the main row", patience, |screen| {
            let top = Window::top_row(screen);
            ["+1", "+2"].into_iter().find(|marker| top.contains(marker))
        });
    viewer.click_top(overflow);
    viewer.drive(b"", "Chats");
    viewer.send(b"\x1b");
    viewer.wait_for_frame(b"", "closed chat list", patience, |screen| {
        (!screen.contents().contains("↑↓ choose")).then_some(())
    });
    viewer.drive(b"unchanged\r", "mac reply #2: unchanged");
    viewer.resize(160);
    top_with(&mut viewer, "Build API @ Linux");
    viewer.click_top("Build API @ Linux");
    viewer.drive_within(b"", "linux reply #6: still attached", patience);
    viewer.drive(b"\x1b[113;6u", "End this chat on Linux?");
    viewer.wait_for_frame(
        b"y",
        "closed chat disappears on both devices",
        patience,
        |screen| {
            let top = Window::top_row(screen);
            (top.contains("Local Build") && top.contains(work_title) && !top.contains("Build API"))
                .then_some(())
        },
    );
    linux_host.drive(b"", "LOCAL_SHELL>");
    assert_eq!(hosts.map(launches), before);
}

#[test]
fn linked_full_screen_wheel_scrolls_the_mac_pane_and_reaches_the_host_at_its_edge() {
    let temp = tempfile::tempdir().unwrap();
    let host_profile = Profile::new(temp.path(), "workbox");
    let viewer_profile = Profile::new(temp.path(), "mac");
    host_profile.ok(&["init"]);
    viewer_profile.ok(&["init"]);
    pair(&viewer_profile, &host_profile, "Workbox", "Mac");
    Window::seed(&host_profile, "writers", "opencode");
    Window::seed(&viewer_profile, "reader", "shell");
    fs::write(
        host_profile.home.join("bin/opencode"),
        r#"#!/bin/sh
case "$1" in
  --version) echo 2.0.0; exit 0 ;;
  api) echo '{"data":[]}'; exit 0 ;;
esac
/bin/stty raw -echo
set -- $(/bin/stty size)
rows=$1
sidebar=$(($2 - 22))
printf '\033[?1049h\033[?1003h\033[?1006h\033]7501;state=idle\007'
y=1
while [ "$y" -le "$rows" ]; do
    printf '\033[%s;%sH\033[44m\033[K\033[0m' "$y" "$sidebar"
    if [ "$y" -ge 2 ] && [ "$y" -le "$((rows - 4))" ]; then printf '\033[%s;2Hmessage row %02d' "$y" "$((y - 1))"; fi
    y=$((y + 1))
done
tabwidth=$(((sidebar - 1) / 3))
add_col=$((3 * tabwidth + 2))
printf '\033[1;1H\033[44m%-*s\033[1;45m%-*s\033[22;44m%-*s\033[0m +\033[K' \
    "$tabwidth" '   First chat' "$tabwidth" '   Second chat' "$tabwidth" '   Third chat'
printf '\033[2;%sH\033[44mContext\033[0m' "$((sidebar + 1))"
printf '\033[%s;2H┃\033[%s;2H┃ Prompt\033[%s;2H┃\033[%s;2HStatus\033[%s;10H' \
    "$((rows - 3))" "$((rows - 2))" "$((rows - 1))" "$rows" "$((rows - 2))"
report=
while :; do
    byte=$(/bin/dd bs=1 count=1 2>/dev/null) || exit
    report=$report$byte
    case "$byte" in
        M|m)
            case "$report" in
                *"[<64;"*M) printf '\0337\033[2;2Hhost scrolled\0338' ;;
                *"[<0;${add_col};1M") printf '\0337\033[%s;2Hadd button clicked\0338' "$((rows - 4))" ;;
            esac
            report= ;;
    esac
done
"#,
    )
    .unwrap();
    let mut host = Window::open_at(&host_profile, 36, 140);
    host.drive(b"", "message row 01");
    let mut viewer = Window::open_at(&viewer_profile, 20, 100);
    let title = "Workbox: writers";
    viewer.wait_for_frame(b"", title, Duration::from_secs(10), |s| {
        Window::top_row(s).contains(title).then_some(())
    });
    viewer.click_top(title);
    let live = viewer.drive(b"", "Status");
    assert!(!live.contains("message row 01"));
    let wheel = b"\x1b[<64;58;7M";
    let viewport = |s: &vt100::Screen, first: &str| {
        let rows: Vec<_> = s.rows(0, s.size().1).collect();
        let footer = rows.iter().position(|r| r.contains("Status"))?;
        let top = rows.iter().find(|r| r.contains(first))?;
        let tab_bar = rows.iter().position(|r| r.contains("Second chat"))?;
        (footer == rows.len() - 1
            && rows[footer - 2].contains("Prompt")
            && top.contains("Context")
            && rows[tab_bar].contains("First chat")
            && rows[tab_bar].contains("Third chat")
            && rows[tab_bar].contains('+')
            && rows[tab_bar + 1] == *top)
            .then_some(())
    };
    // These are normal terminal wheel reports in an empty part of the message row.
    // Consume the local overflow, then the next report must reach the hosted TUI.
    let steps = || {
        live.lines()
            .find_map(|line| {
                let (_, rest) = line.split_once("message row ")?;
                rest.get(..2)?.parse::<usize>().ok()
            })
            .unwrap()
            .saturating_sub(1)
            .div_ceil(3)
    };
    viewer.wait_for_frame(
        &wheel.repeat(steps()),
        "oldest visible row",
        Duration::from_secs(5),
        |s| viewport(s, "message row 01"),
    );
    viewer.wait_for_frame(wheel, "host wheel", Duration::from_secs(5), |s| {
        viewport(s, "host scrolled")
    });
    let (y, x) = viewer
        .screen
        .screen()
        .rows(0, 100)
        .enumerate()
        .find_map(|(y, line)| {
            let (left, _) = line.split_once('+')?;
            line.contains("Third chat")
                .then_some((y + 1, left.width() + 1))
        })
        .unwrap();
    viewer.drive(
        format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes(),
        "add button clicked",
    );
}

#[test]
fn typing_on_the_host_keeps_the_linked_draft_and_cursor_inside_its_composer() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    linux.ok(&["init"]);
    mac.ok(&["init"]);
    pair(&mac, &linux, "Linux", "Mac");
    Window::seed(&linux, "drafts", "opencode");
    Window::seed(&mac, "reader", "shell");
    fs::write(
        linux.home.join("bin/opencode"),
        include_bytes!("fixtures/live-composer.sh"),
    )
    .unwrap();

    let mut host = Window::open_at(&linux, 68, 282);
    host.drive(b"", "Conversation");
    let mut viewer = Window::open_at(&mac, 29, 120);
    let title = "Linux: drafts";
    viewer.drive_within(b"", title, Duration::from_secs(10));
    viewer.click_top(title);

    let check = |window: &mut Window, draft: &str| {
        window.wait_for_frame(
            b"",
            "live draft, insertion point and sidebar",
            Duration::from_secs(5),
            |s| {
                let (height, width) = s.size();
                let rows: Vec<_> = s.rows(0, width).collect();
                let sidebar = rows.iter().find_map(|line| {
                    line.find("Context").filter(|_| !line.contains("compacted"))
                })? - 1;
                let (left, right) = rows
                    .iter()
                    .find_map(|line| line.split_once(" Context compacted "))?;
                let left_arm = left.chars().filter(|&ch| ch == '─').count();
                let right_arm = right.chars().filter(|&ch| ch == '─').count();
                let (cy, cx) = s.cursor_position();
                let draft_rows: Vec<_> = rows
                    .iter()
                    .filter_map(|line| line.split_once('┃').map(|(_, text)| text.trim()))
                    .filter(|text| !text.is_empty())
                    .collect();
                let caret_line = &rows[usize::from(cy)];
                let last = draft_rows.last().copied().unwrap_or("");
                let rail = caret_line.chars().position(|c| c == '┃')?;
                let cursor = rail + 3 + last.chars().count() + draft.len() - draft.trim_end().len();
                (!s.hide_cursor()
                    && left_arm > 0
                    && left_arm.abs_diff(right_arm) <= 1
                    && rows.iter().filter(|line| line.contains("All ▾")).count() == 1
                    && cy == height - 3
                    && usize::from(cx) == cursor
                    && cx < sidebar as u16
                    && rows.last()?.trim() == "Status"
                    && draft_rows.join(" ") == draft.trim_end()
                    && (draft.len() < width as usize || draft_rows.len() > 1))
                    .then_some(())
            },
        );
    };
    let mut draft = String::new();
    for chunk in [
        "Typing",
        " ",
        "on Linux should keep every word inside the Mac text box while the cursor follows ",
        "this draft across the first wrap and back again.",
        "X",
    ] {
        host.send(chunk.as_bytes());
        draft.push_str(chunk);
        check(&mut viewer, &draft);
    }
    host.send(b"\x7f");
    draft.pop();
    check(&mut viewer, &draft);
    viewer.resize_to(23, 94);
    check(&mut viewer, &draft);
    host.send(b" Now keep typing after resizing.");
    draft.push_str(" Now keep typing after resizing.");
    check(&mut viewer, &draft);
    let continuation = " Keep writing across the width of the host as well so the Mac has to join the physical input rows and wrap them again.";
    host.send(continuation.as_bytes());
    draft.push_str(continuation);
    check(&mut viewer, &draft);
    check(&mut host, &draft);
}

#[test]
fn linked_chat_fits_both_terminals_while_they_resize_and_switch_tabs() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    let desk = Profile::new(temp.path(), "desk");
    linux.ok(&["init"]);
    mac.ok(&["init"]);
    desk.ok(&["init"]);
    pair(&mac, &linux, "Linux", "Mac");
    pair(&desk, &linux, "Linux", "Desk");
    Window::seed(&mac, "project", "shell");
    Window::seed(&desk, "reader", "shell");
    Window::seed(&linux, "workbox", "codex");
    let state = linux.state.join("crit/workspace.json");
    let mut workspace: serde_json::Value =
        serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    workspace["projects"][0]["workspaces"][0]["sessions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind": "shell"}));
    fs::write(&state, workspace.to_string()).unwrap();

    // Draw like an interactive chat: the transcript starts at the top, and the
    // input and its right-aligned help share the last row of the actual PTY.
    let paragraph = concat!(
        "A long answer should wrap to the available columns on each display. ",
        "Both readers can follow the same sentence all the way to the last word. ",
        "The application paints a message background and a hanging indent at every break. ",
        "Previously the narrow terminal showed a long row followed by a fragment at every host line ending."
    );
    fs::write(
        linux.home.join("bin/codex"),
        r#"#!/bin/sh
case "$1" in --version) echo 2.0.0-fixture; exit 0;; esac
/bin/stty -echo
printf '\033]7501;state=idle\007'
# Draw the initial PTY immediately, like the app. Subsequent input requests
# a named frame once its host has reached the indicated size.
stage=initial
wanted_rows=34
wanted_cols=184
while :; do
    previous=
    while :; do
        size=$(/bin/stty size) || exit
        set -- $size
        if [ "$size" != "$previous" ]; then
            prompt="input: $stage"
            printf '\033[H\033[2Jconversation %s (%sx%s)' "$stage" "$1" "$2"
            /usr/bin/awk -v width="$2" -v message='__PARAGRAPH__' 'BEGIN {
                n = split(message, words, " "); line = ""; prefix = "› "
                for (i = 1; i <= n; i++) {
                    if (length(line) + length(words[i]) + 1 > width - 3) {
                        printf "\r\n\033[48;5;238m\033[K%s%s\033[0m", prefix, line
                        prefix = "  "; line = ""
                    }
                    line = line (line == "" ? "" : " ") words[i]
                }
                printf "\r\n\033[48;5;238m\033[K%s%s\033[0m", prefix, line
            }'
            printf '\033[%s;1H%s%*s' "$1" "$prompt" "$(($2 - ${#prompt}))" '[Enter]'
            printf '\033[%s;%sH' "$1" "$((${#prompt} + 1))"
            previous=$size
        fi
        [ "$1 $2" = "$wanted_rows $wanted_cols" ] && break
        /bin/sleep 0.02
    done
    read -r stage wanted_rows wanted_cols || exit 0
done
"#
        .replace("__PARAGRAPH__", paragraph),
    )
    .unwrap();

    let prompt = |window: &mut Window, input: &[u8], stage: &str, (rows, cols): (u16, u16)| {
        let transcript = format!("conversation {stage} ({rows}x{cols})");
        let text = format!("input: {stage}");
        let footer = format!(
            "{text}{:>width$}",
            "[Enter]",
            width = usize::from(cols) - text.len()
        );
        window.wait_for_frame(input, &footer, Duration::from_secs(5), |screen| {
            let (y, x) = screen.cursor_position();
            let top = y.checked_sub(rows - 1)?;
            // Any scrollbar in the larger pane is outside the agent's grid.
            let mut lines = screen.rows(0, cols).skip(usize::from(top));
            (usize::from(x) == text.len()
                && lines.next()?.trim_end() == transcript
                && lines.nth(usize::from(rows - 2))? == footer)
                .then_some(y)
        })
    };

    let paragraph_letters: String = paragraph.split_whitespace().collect();
    let fitted_prompt = |window: &mut Window, stage: &str| {
        let prompt = format!("input: {stage}");
        let title = format!("conversation {stage} (");
        window.wait_for_frame(b"", &prompt, Duration::from_secs(5), |screen| {
            let (rows, cols) = screen.size();
            let inset = match cols {
                0..40 => 0,
                40..80 => 1,
                _ => 2,
            };
            let cols = cols - 2 * inset;
            let lines: Vec<_> = screen.rows(inset, cols).collect();
            let last = lines.last()?;
            // Every word is reachable in reading order, regardless of where it wrapped.
            let text: String = lines
                .iter()
                .flat_map(|line| line.split_whitespace())
                .collect();
            let mut expected = String::from("› ");
            let mut native_rows = Vec::new();
            for word in paragraph.split_whitespace() {
                if expected.width() + word.len() + usize::from(!expected.ends_with(' '))
                    >= usize::from(cols)
                {
                    native_rows.push(expected);
                    expected = "  ".to_owned();
                }
                if !expected.ends_with(' ') {
                    expected.push(' ');
                }
                expected.push_str(word);
            }
            native_rows.push(expected);
            let start = lines
                .iter()
                .position(|row| row.trim_end() == native_rows[0])?;
            (lines
                .get(start..start + native_rows.len())?
                .iter()
                .zip(&native_rows)
                .all(|(shown, expected)| shown.trim_end() == expected)
                && last.starts_with(&prompt)
                && last.ends_with("[Enter]")
                && last.len() == usize::from(cols)
                && lines.iter().any(|row| row.starts_with(&title))
                && text.contains(&paragraph_letters)
                && screen.cursor_position() == (rows - 1, inset + prompt.len() as u16))
                .then_some(())
        })
    };

    let mut host = Window::open_at(&linux, 36, 184);
    assert_eq!(prompt(&mut host, b"", "initial", (34, 184)), 35);

    let mut viewer = Window::open_at(&mac, 23, 110);
    let title = "Linux: workbox";
    viewer.wait_for_frame(b"", title, Duration::from_secs(10), |screen| {
        Window::top_row(screen).contains(title).then_some(())
    });
    viewer.click_top(title);
    fitted_prompt(&mut viewer, "initial");
    // Changing only the small window must reflow the existing screen even though
    // the host PTY gets no SIGWINCH or new agent output.
    viewer.resize_to(17, 76);
    fitted_prompt(&mut viewer, "initial");
    viewer.resize_to(23, 110);
    fitted_prompt(&mut viewer, "initial");

    let mut other_viewer = Window::open_at(&desk, 42, 224);
    other_viewer.wait_for_frame(b"", title, Duration::from_secs(10), |screen| {
        Window::top_row(screen).contains(title).then_some(())
    });
    other_viewer.click_top(title);
    fitted_prompt(&mut other_viewer, "initial");

    // Two live panes in one real viewer: the split gutters leave 88 of its
    // 180 columns for the chat. The host keeps its 184-column PTY.
    viewer.resize_to(30, 180);
    viewer.drive(b"\x1b[44;6u", "LOCAL_SHELL>");
    viewer.wait_for_frame(
        b"",
        "split chat footer and separate shell",
        Duration::from_secs(5),
        |screen| {
            let footer = screen.rows(1, 88).last()?;
            (footer.starts_with("input: initial") && footer.ends_with("[Enter]")).then_some(())
        },
    );
    viewer.send(b"\x1b[<0;12;6M\x1b[<0;12;6mfromsplit 34 184\r");
    prompt(&mut host, b"", "fromsplit", (34, 184));
    viewer.drive(b"\x1b[<0;110;6M\x1b[<0;110;6mexit\r", "input: fromsplit");
    viewer.resize_to(23, 110);
    fitted_prompt(&mut viewer, "fromsplit");

    // Even typing from the small Mac must leave the full Linux footer at the desktop edge.
    viewer.send(b"attached 34 184\r");
    assert_eq!(prompt(&mut host, b"", "attached", (34, 184)), 35);
    fitted_prompt(&mut viewer, "attached");
    fitted_prompt(&mut other_viewer, "attached");
    other_viewer.resize_to(23, 90);
    fitted_prompt(&mut other_viewer, "attached");

    // A tab switch on either device keeps the native dimensions and the live process.
    host.drive(b"\x1b[9;5u", "LOCAL_SHELL>");
    viewer.send(b"alone 34 184\r");
    fitted_prompt(&mut viewer, "alone");
    host.send(b"\x1b[9;5u");
    assert_eq!(
        prompt(&mut host, b"returned 34 184\r", "returned", (34, 184)),
        35
    );

    // A taller and wider viewer reassembles the same message and anchors its
    // footer locally. Checking the actual host prompt also detects stray SIGWINCH.
    host.resize_to(18, 70);
    viewer.resize_to(30, 152);
    viewer.send(b"larger 17 70\r");
    assert_eq!(prompt(&mut host, b"", "larger", (17, 70)), 17);
    fitted_prompt(&mut viewer, "larger");
    fitted_prompt(&mut other_viewer, "larger");
    host.send(b"fromhost 17 70\r");
    fitted_prompt(&mut viewer, "fromhost");

    viewer.drive(b"\x1b[9;5u", "LOCAL_SHELL>");
    assert_eq!(prompt(&mut host, b"hidden 17 70\r", "hidden", (17, 70)), 17);
    viewer.send(b"\x1b[9;5u");
    fitted_prompt(&mut viewer, "hidden");
    viewer.send(b"visible 17 70\r");
    assert_eq!(prompt(&mut host, b"", "visible", (17, 70)), 17);
    fitted_prompt(&mut viewer, "visible");

    drop(viewer);
    assert_eq!(
        prompt(&mut host, b"detached 17 70\r", "detached", (17, 70)),
        17
    );
}

#[test]
fn attaching_inside_an_agent_picker_keeps_its_columns_and_restores_the_chat() {
    let temp = tempfile::tempdir().unwrap();
    let host = Profile::new(temp.path(), "host");
    let reader = Profile::new(temp.path(), "reader");
    host.ok(&["init"]);
    reader.ok(&["init"]);
    pair(&reader, &host, "Host", "Reader");
    Window::seed(&host, "project", "opencode");
    Window::seed(&reader, "other", "shell");
    // A two-column command picker opens over a chat. Dismissing it restores
    // the saved buffer and cursor; the application does not repaint the chat.
    fs::write(
        host.home.join("bin/opencode"),
        r#"#!/bin/sh
case "$1" in --version) echo 2.0.0; exit 0;; api) echo '{"data":[]}'; exit 0;; esac
/bin/stty -echo
printf '\033]7501;state=idle\007\033[2J\033[Horiginal conversation\033[4;1Hdraft> '
printf '\033[?1049h\033[?25l\033[2;3HSearch commands\033[2;71Hesc'
printf '\033[3;3H│ Switch model\033[3;57H│\033[3;65Hctrl+x m'
printf '\033[4;3H│ Open settings\033[4;57H│\033[4;69Htab'
printf '\033[5;3H│ View status\033[5;57H│\033[5;65Hctrl+x s'
read -r line
printf '\033[?1049l\033[?25h%s' "$line"
exec /bin/sleep 30
"#,
    )
    .unwrap();
    let mut hosted = Window::open_at(&host, 30, 110);
    hosted.drive(b"", "Search commands");
    let mut viewer = Window::open_at(&reader, 18, 68);
    let title = "Host: project";
    viewer.wait_for_frame(b"", title, Duration::from_secs(10), |s| {
        Window::top_row(s).contains(title).then_some(())
    });
    viewer.click_top(title);
    for (rows, cols) in [(18, 68), (13, 46), (38, 150), (18, 68)] {
        viewer.resize_to(rows, cols);
        viewer.wait_for_frame(b"", "aligned picker", Duration::from_secs(5), |s| {
            let lines: Vec<_> = s.rows(0, cols).collect();
            let at = lines.iter().position(|s| s.contains("Switch model"))?;
            let middle = lines.get(at + 1)?;
            let last = lines.get(at + 2)?;
            let divider = lines[at].rfind('│')?;
            (middle.contains("Open settings")
                && last.contains("View status")
                && lines[at].contains("ctrl+x m")
                && middle.contains("tab")
                && last.contains("ctrl+x s")
                && middle.rfind('│') == Some(divider)
                && last.rfind('│') == Some(divider))
            .then_some(())
        });
    }
    viewer.drive(b"returned\r", "draft> returned");
    viewer.drive(b"", "original conversation");
    hosted.drive(b"", "draft> returned");
}

#[test]
fn a_linked_model_picker_stays_centered_over_chat_when_the_viewer_grows() {
    let temp = tempfile::tempdir().unwrap();
    let host = Profile::new(temp.path(), "host");
    let reader = Profile::new(temp.path(), "reader");
    host.ok(&["init"]);
    reader.ok(&["init"]);
    pair(&reader, &host, "Host", "Reader");
    Window::seed(&host, "project", "opencode");
    Window::seed(&reader, "other", "shell");
    fs::write(
        host.home.join("bin/opencode"),
        r#"#!/bin/sh
case "$1" in --version) echo 2.0.0; exit 0;; api) echo '{"data":[]}'; exit 0;; esac
/bin/stty -echo
set -- $(/bin/stty size)
left=$((($2 - 60) / 2 + 1))
transcript='A long transcript line extends past the picker on both sides of the screen.'
paint_chat() {
    printf '\033[48;5;233m\033[2J\033[2;1HOriginal conversation'
    y=3
    while [ "$y" -le 18 ]; do
        printf '\033[%s;2H%s' "$y" "$transcript"
        y=$((y + 1))
    done
    printf '\033[0m'
}
paint_row() {
    printf '\033[%s;%sH\033[48;5;%sm%-60s\033[0m' "$1" "$left" "$2" "$3"
}
printf '\033]7501;state=idle\007\033[?1049h'
paint_chat
paint_row 7 235 ''
paint_row 8 235 '    Search models                                    esc'
paint_row 9 235 ''
paint_row 10 237 '    Selected model'
paint_row 11 235 '    Other model'
paint_row 12 236 ''
paint_row 13 236 '    connect integration ctrl+a           favorite ctrl+f'
paint_row 14 236 ''
printf '\033[8;%sH' "$((left + 4))"
read -r text
paint_chat
printf '\033[21;1HDraft: %s' "$text"
exec /bin/sleep 30
"#,
    )
    .unwrap();
    let mut hosted = Window::open_at(&host, 30, 110);
    hosted.drive(b"", "Search models");
    let mut viewer = Window::open_at(&reader, 20, 72);
    let title = "Host: project";
    viewer.wait_for_frame(b"", title, Duration::from_secs(10), |s| {
        Window::top_row(s).contains(title).then_some(())
    });
    viewer.click_top(title);
    for (rows, cols) in [(20, 72), (36, 164), (19, 68), (38, 186)] {
        viewer.resize_to(rows, cols);
        viewer.wait_for_frame(b"", "centered model picker", Duration::from_secs(5), |s| {
            let lines: Vec<_> = s.rows(0, cols).collect();
            let (y, line) = lines
                .iter()
                .enumerate()
                .find(|(_, line)| line.contains("Search models"))?;
            let x = line.split_once("Search models")?.0.width() as u16 - 4;
            if (x * 2 + 60).abs_diff(cols) > 2
                || !lines.get(y + 2)?.contains("Selected model")
                || !lines.get(y + 3)?.contains("Other model")
                || !lines.get(y + 5)?.contains("favorite ctrl+f")
            {
                return None;
            }
            for (row, color) in [(y, 235), (y + 2, 237), (y + 3, 235), (y + 5, 236)] {
                if !(x..x + 60).all(|col| {
                    s.cell(row as u16, col).unwrap().bgcolor() == vt100::Color::Idx(color)
                }) || s.cell(row as u16, x + 60)?.bgcolor() == vt100::Color::Idx(color)
                {
                    return None;
                }
            }
            Some(())
        });
    }
    viewer.drive(b"returned\r", "Draft: returned");
    viewer.drive(b"", "Original conversation");
    hosted.drive(b"", "Draft: returned");
}

#[test]
fn paired_windows_start_interactive_jobs_on_either_host_and_reopen_without_restarting() {
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    let (linux_checkout, mac_checkout) = linked_checkouts(&linux, &mac);
    seed_idle_claude(&linux, &linux_checkout, None);
    seed_idle_claude(&mac, &mac_checkout, None);
    fs::write(mac_checkout.join("note.txt"), "only on the Mac\n").unwrap();

    let mut linux_window = Window::open(&linux);
    linux_window.drive(b"", "LOCAL_SHELL>");
    let mut mac_window = Window::open(&mac);
    mac_window.drive(b"", "LOCAL_SHELL>");
    await_status(&linux, &format!("  Mac: {}", mac_checkout.display()));
    await_status(&mac, &format!("  Linux: {}", linux_checkout.display()));

    let patience = Duration::from_secs(30);
    linux_window.drive(b"\x1b[116;6u", "Mac · its checkout as it is");
    linux_window.drive(b"\x1b[A\x1b[A", "▎ Mac · its checkout as it is");
    linux_window.drive_within(b"\r", "claude ready on mac", patience);
    linux_window.drive(b"", "checkout note: only on the Mac");
    linux_window.drive(b"from-linux\r", "mac reply #1: from-linux");
    assert!(!linux_checkout.join("note.txt").exists());
    let first_launch = launches(&mac);
    assert_eq!(first_launch, ["fresh"]);
    assert!(launches(&linux).is_empty());

    // Quitting the viewing UI detaches. The same Mac process can be reopened later.
    linux_window.confirm_exit(b"\x1b[21~", "Exit Crit");
    mac_window.drive(
        b"printf 'still the host shell\\n'\r",
        "\n  still the host shell",
    );
    await_status(&linux, "Mac · idle");
    let mut linux_window = Window::open(&linux);
    linux_window.drive(b"", "LOCAL_SHELL>");
    linux_window.wait_for_frame(b"", "Mac chat on the top row", patience, |screen| {
        Window::top_row(screen).contains("Mac:").then_some(())
    });
    linux_window.click_top("Mac:");
    linux_window.drive_within(b"", "mac reply #1: from-linux", patience);
    linux_window.drive(b"after-reopen\r", "mac reply #2: after-reopen");
    assert_eq!(launches(&mac), first_launch);
    assert!(launches(&linux).is_empty());

    // The reverse direction exercises the other device row, including the uncommitted file.
    mac_window.drive(b"\x1b[116;6u", "Linux · send this checkout first");
    mac_window.drive(b"\x1b[A", "▎ Linux · send this checkout first");
    mac_window.drive_within(b"\r", "claude ready on linux", patience);
    mac_window.drive(b"", "checkout note: only on the Mac");
    mac_window.drive(b"from-mac\r", "linux reply #1: from-mac");
    assert_eq!(launches(&linux), ["fresh"]);
    assert_eq!(launches(&mac), first_launch);

    // Explicit close targets the original hosting pane, also when the host dials SSH.
    linux_window.drive(b"\x1b[119;6u", "End this chat on Mac?");
    linux_window.drive_within(b"y", "linux reply #1: from-mac", patience);
    eventually("the closed Mac chat is still listed", || {
        !linux.ok(&["status"]).contains("Mac · idle")
    });
    mac_window.drive(b"still-running\r", "linux reply #2: still-running");
}

#[test]
fn closing_the_dialing_hosts_last_chat_ends_its_process_and_acknowledges_the_viewer() {
    let temp = tempfile::tempdir().unwrap();
    let host = Profile::new(temp.path(), "mac");
    let viewer = Profile::new(temp.path(), "linux");
    host.ok(&["init"]);
    viewer.ok(&["init"]);
    pair(&host, &viewer, "Linux", "Mac");
    Window::seed(&viewer, "local", "shell");
    Window::seed(&host, "remote-project", "claude");
    fs::write(
        host.home.join("bin/claude"),
        r#"#!/bin/sh
case "$1" in --version) echo 2.0.0; exit 0;; esac
echo "$$" > "$HOME/agent-pid"
printf '\033]7501;state=idle\007last chat on the Mac'
exec /bin/sleep 120
"#,
    )
    .unwrap();
    let mut host_window = Window::open(&host);
    host_window.drive(b"", "last chat on the Mac");
    let pid: i32 = fs::read_to_string(host.home.join("agent-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let patience = Duration::from_secs(12);
    let mut window = Window::open(&viewer);
    let tab = "Mac: remote-project";
    window.drive_within(b"", tab, patience);
    window.click_top(tab);
    window.drive_within(b"", "last chat on the Mac", patience);
    window.drive(b"\x1b[119;6u", "End this chat on Mac?");
    window.drive_within(b"y", "LOCAL_SHELL>", patience);
    eventually("the host window did not close cleanly", || {
        host_window
            .child
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
    host_window.child = None;
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "the hosted agent is still alive"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[test]
fn jobs_move_between_paired_windows_with_their_chats() {
    const LINUX_CHAT: &str = "0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e11";
    const MAC_CHAT: &str = "0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e22";
    let patience = Duration::from_secs(30);
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    let (linux_checkout, mac_checkout) = linked_checkouts(&linux, &mac);
    // Neither device has a remote. Only the offload can bring the stale clone current.
    git(&mac_checkout, &["remote", "remove", "origin"]);
    for progress in ["first", "second", "third"] {
        fs::write(linux_checkout.join("progress"), progress).unwrap();
        git(&linux_checkout, &["add", "progress"]);
        git(&linux_checkout, &["commit", "-qm", progress]);
    }
    seed_idle_claude(&linux, &linux_checkout, Some(LINUX_CHAT));
    seed_idle_claude(&mac, &mac_checkout, Some(MAC_CHAT));
    fs::write(
        mac.config.join("crit/device-name"),
        "macbook-with-a-long-hostname-that-must-leave-room-for-job-names",
    )
    .unwrap();
    let workspace = linux.state.join("crit/workspace.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&workspace).unwrap()).unwrap();
    saved["projects"][0]["workspaces"][0]["sessions"][0]["label"] = json!("Draft");
    fs::write(workspace, saved.to_string()).unwrap();
    let resumes = |profile: &Profile, chat: &str| {
        let resumed = format!("resume {chat}");
        launches(profile)
            .iter()
            .filter(|line| **line == resumed)
            .count()
    };

    let mut linux_window = Window::open(&linux);
    linux_window.drive(b"", "claude ready on linux");
    let mut mac_window = Window::open(&mac);
    mac_window.drive(b"", "claude ready on mac");
    await_status(&mac, &format!("  Linux: {}", linux_checkout.display()));
    await_status(&linux, &format!("  Mac: {}", mac_checkout.display()));
    await_status(&mac, "Linux · idle");

    // Request the selected Linux chat and confirm by mouse.
    mac_window.drive(b"\x1bOQ", "Offload here");
    mac_window.click_offload_job("Draft", "Offload here");
    mac_window.drive(b"", "Move this job from Linux to this device?");
    mac_window.click_text("y confirm");
    mac_window.drive_within(b"", "Linux is moving the job here", patience);
    eventually("the Linux job did not open on the Mac", || {
        resumes(&mac, LINUX_CHAT) == 1
    });
    assert_eq!(
        git_output(&mac_checkout, &["rev-parse", "HEAD"]),
        git_output(&linux_checkout, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        fs::read_to_string(mac_checkout.join("progress")).unwrap(),
        "third"
    );
    let turn = claude_turn(&mac, &mac_checkout, LINUX_CHAT);
    assert_eq!(turn["cwd"], json!(mac_checkout));
    assert_eq!(
        turn["message"]["content"],
        json!(format!("read {}/note.txt", mac_checkout.display()))
    );
    // It closed on Linux, whose window keeps its terminal.
    eventually("the job is still listed on Linux", || {
        !mac.ok(&["status"]).contains("Linux · ")
    });
    linux_window.drive(b"", "LOCAL_SHELL>");

    // Send the same chat back, selecting its row and destination in the UI.
    fs::write(mac_checkout.join("note.txt"), "uncommitted\n").unwrap();
    fs::write(mac_checkout.join("draft.txt"), "new file\n").unwrap();
    fs::write(mac_checkout.join(".gitignore"), "build-cache\n").unwrap();
    fs::write(mac_checkout.join("build-cache"), "local cache\n").unwrap();
    mac_window.drive(b"\r\x1bOQ", "Offload jobs");
    mac_window.drive_within(b"", "Draft (inherited)", patience);
    mac_window.click_offload_job("Draft (inherited)", "Send to…");
    mac_window.drive(b"", "Move Draft (inherited) to which device?");
    mac_window.click_text("▎ Linux");
    mac_window.drive(b"", "Enter offload");
    mac_window.click_text("Enter offload");
    mac_window.drive_within(b"", "claude ready on linux", patience);
    mac_window.drive(b"moved-chat\r", "linux reply #1: moved-chat");
    assert_eq!(resumes(&linux, LINUX_CHAT), 2, "{:?}", launches(&linux));
    assert_eq!(
        fs::read_to_string(linux_checkout.join("note.txt")).unwrap(),
        "uncommitted\n"
    );
    assert_eq!(
        fs::read_to_string(linux_checkout.join("draft.txt")).unwrap(),
        "new file\n"
    );
    assert!(!linux_checkout.join("build-cache").exists());
    let turn = claude_turn(&linux, &linux_checkout, LINUX_CHAT);
    assert_eq!(turn["cwd"], json!(linux_checkout));
    assert_eq!(
        turn["message"]["content"],
        json!(format!("read {}/note.txt", linux_checkout.display()))
    );
    eventually("the moved session is not a job of Linux", || {
        mac.ok(&["status"]).matches("Linux · idle").count() == 1
    });
    for repository in [&mac_checkout, &linux_checkout] {
        assert_eq!(git_output(repository, &["for-each-ref", "refs/crit"]), "");
    }
    let offers = linux.state_dir().join("offers");
    assert!(!offers.read_dir().is_ok_and(|mut devices| {
        devices.any(|device| device.unwrap().path().read_dir().unwrap().count() != 0)
    }));
}

#[path = "link/placement.rs"]
mod placement;

#[path = "link/work_access.rs"]
mod work_access;
