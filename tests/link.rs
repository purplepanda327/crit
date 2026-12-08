use portable_pty::{CommandBuilder, PtySize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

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
        self.state.join("crit/link")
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
    _master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    frames: mpsc::Receiver<Vec<u8>>,
    screen: vt100::Parser,
}

impl Window {
    fn seed(profile: &Profile, project_name: &str, agent: &str) {
        let project = profile.home.join(project_name);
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
                "#!/bin/sh\ncase \"$1\" in --version) echo 2.0.0; exit 0;; api) printf '%s\\n' '{{\"data\":[]}}'; exit 0;; esac\n\
                 printf '\\033]7501;state=working\\007{agent} pane ready\\n'\nexec /bin/sleep 30\n"
            )).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    fn open(profile: &Profile) -> Self {
        let pty = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows: 25,
                cols: 160,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new(CRIT);
        command.arg("--no-kitty");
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
            ("PS1", "MAC_SHELL> "),
            ("OPENCODE_DISABLE_AUTOUPDATE", "1"),
            ("DISABLE_AUTOUPDATER", "1"),
        ] {
            command.env(key, value);
        }
        command.env_remove("CLAUDE_CONFIG_DIR");
        let child = pty.slave.spawn_command(command).unwrap();
        drop(pty.slave);
        let writer = pty.master.take_writer().unwrap();
        let mut reader = pty.master.try_clone_reader().unwrap();
        let (tx, frames) = mpsc::channel();
        thread::spawn(move || {
            let mut bytes = [0; 8192];
            while let Ok(n) = reader.read(&mut bytes) {
                if n == 0 || tx.send(bytes[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child: Some(child),
            _master: pty.master,
            writer,
            frames,
            screen: vt100::Parser::new(25, 160, 0),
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
        self.send(input);
        let deadline = Instant::now() + patience;
        loop {
            let screen = self.screen.screen().contents();
            if screen.contains(expected) {
                return screen;
            }
            let bytes = self
                .frames
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("{expected:?} not visible ({error}):\n{screen}"));
            self.screen.process(&bytes);
        }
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

#[test]
fn linked_windows_show_read_only_jobs_and_restore_the_same_crit_id() {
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
    Window::seed(&mac, "mac-project", "shell");

    let mut linux_window = Window::open(&linux);
    linux_window.drive(b"", "claude pane ready");
    let mut work_window = Window::open(&workbox);
    work_window.drive(b"", "opencode pane ready");
    let mut mac_window = Window::open(&mac);
    mac_window.drive(b"", "MAC_SHELL>");
    await_status(&mac, "Linux · running");
    await_status(&mac, "Workbox · running");
    mac_window.drive(b"\x1bOS", "Workspace overview");
    mac_window.drive(b"", "Personal");
    let personal = mac_window.drive(b"]", "Linux · running · claude · linux-project");
    assert!(!personal.contains("Workbox · running"));
    let work = mac_window.drive(b"]", "Workbox · running · opencode · work-project");
    assert!(!work.contains("Linux · running"));
    let personal = mac_window.drive(b"[", "Linux · running · claude · linux-project");
    assert!(!personal.contains("Workbox · running"));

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
    mac_window.drive(b"", "Linux · stopped · claude · linux-project");
    assert_eq!(read_linux_id("stopped"), id);
    let mut linux_window = Window::open(&linux);
    linux_window.drive(b"", "claude pane ready");
    mac_window.drive(b"", "Linux · running · claude · linux-project");
    assert_eq!(read_linux_id("running"), id);

    mac_window.drive(b"j", &format!("Crit ID: {id}"));
    mac_window.drive(b"\rx]", "Workbox · running · opencode · work-project");
    mac_window.drive(b"\x1b", "MAC_SHELL>");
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

/// A window with a terminal and a stand-in for Claude Code, which waits for its user and
/// records how it was launched. The agent's pane reopens the saved chat `chat`: that is how
/// Crit knows a pane's chat on every platform.
fn seed_idle_claude(profile: &Profile, project: &str, checkout: &Path, chat: &str) {
    Window::seed(profile, project, "claude");
    let path = profile.home.join("bin/claude");
    fs::write(
        &path,
        "#!/bin/sh\ncase \"$1\" in --version) echo 2.0.0; exit 0;; esac\n\
         printf '%s\\n' \"$*\" >> \"$HOME/claude-launches\"\n\
         printf '\\033]7501;state=idle\\007claude pane ready\\n'\nexec /bin/sleep 120\n",
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = profile.state.join("crit/workspace.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&workspace).unwrap()).unwrap();
    saved["projects"][0]["workspaces"][0]["sessions"] =
        json!([{"kind":"claude", "resume":chat}, {"kind":"shell"}]);
    fs::write(&workspace, saved.to_string()).unwrap();
    let chats = claude_chats(profile, checkout);
    fs::create_dir_all(&chats).unwrap();
    let turn = json!({
        "type":"user", "sessionId":chat, "cwd":checkout, "uuid":chat,
        "message":{"role":"user", "content":format!("read {}/note.txt", checkout.display())},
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

#[test]
fn jobs_move_between_paired_windows_with_their_chats_and_start_on_either() {
    const LINUX_CHAT: &str = "0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e11";
    const MAC_CHAT: &str = "0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e22";
    let patience = Duration::from_secs(30);
    let temp = tempfile::tempdir().unwrap();
    let linux = Profile::new(temp.path(), "linux");
    let mac = Profile::new(temp.path(), "mac");
    linux.ok(&["init"]);
    mac.ok(&["init"]);
    pair(&mac, &linux, "Linux", "Mac");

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
    seed_idle_claude(&linux, "development/crit", &linux_checkout, LINUX_CHAT);
    seed_idle_claude(&mac, "code/crit", &mac_checkout, MAC_CHAT);
    let launches = |profile: &Profile| -> Vec<String> {
        let text = fs::read_to_string(profile.home.join("claude-launches")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    };
    let resumes = |profile: &Profile, chat: &str| {
        let resumed = format!("--resume {chat}");
        launches(profile)
            .iter()
            .filter(|line| line.ends_with(&resumed))
            .count()
    };

    let mut linux_window = Window::open(&linux);
    linux_window.drive(b"", "claude pane ready");
    let mut mac_window = Window::open(&mac);
    mac_window.drive(b"", "claude pane ready");
    await_status(&mac, &format!("  Linux: {}", linux_checkout.display()));
    await_status(&linux, &format!("  Mac: {}", mac_checkout.display()));
    await_status(&mac, "Linux · idle");

    // F4, Personal, the Linux job, m: Linux sends the job, and the Mac fetches it and its chat.
    mac_window.drive(b"\x1bOS", "Workspace overview");
    mac_window.drive(b"]", "Linux · idle · claude");
    mac_window.drive(b"j", "m moves the job here");
    mac_window.drive(b"m", "Move this job from Linux to this device?");
    mac_window.drive_within(b"y", "Linux is moving the job here", patience);
    eventually("the Linux job did not open on the Mac", || {
        resumes(&mac, LINUX_CHAT) == 1
    });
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
    linux_window.drive(b"", "MAC_SHELL>");

    // Ctrl+Shift+T, then Tab: the program runs on Linux, in its checkout as it is.
    mac_window.drive(b"\r\x1b[116;6u", "Run on");
    mac_window.drive(b"\t", "Linux: its checkout as it is");
    mac_window.drive_within(b"\r", "is starting on Linux", patience);
    eventually("the job started from the Mac is not listed", || {
        mac.ok(&["status"]).matches("Linux · idle").count() == 1
    });
    assert_eq!(
        launches(&linux).last().map(String::as_str),
        Some("--dangerously-skip-permissions")
    );
    // It opened behind what the Linux window shows.
    linux_window.drive(b"", "MAC_SHELL>");

    // F4, then m: the Mac's focused session goes to Linux with the checkout's uncommitted
    // change. That session holds the chat that came from Linux, which so returns there.
    fs::write(mac_checkout.join("note.txt"), "uncommitted\n").unwrap();
    mac_window.drive(b"\r\x1bOS", "Workspace overview");
    mac_window.drive(b"m", "to which device?");
    mac_window.drive_within(b"\r", "The session now runs on Linux", patience);
    assert_eq!(resumes(&linux, LINUX_CHAT), 2, "{:?}", launches(&linux));
    assert_eq!(
        fs::read_to_string(linux_checkout.join("note.txt")).unwrap(),
        "uncommitted\n"
    );
    let turn = claude_turn(&linux, &linux_checkout, LINUX_CHAT);
    assert_eq!(turn["cwd"], json!(linux_checkout));
    assert_eq!(
        turn["message"]["content"],
        json!(format!("read {}/note.txt", linux_checkout.display()))
    );
    eventually("the moved session is not a job of Linux", || {
        mac.ok(&["status"]).matches("Linux · idle").count() == 2
    });
    for repository in [&mac_checkout, &linux_checkout] {
        assert_eq!(git_output(repository, &["for-each-ref", "refs/crit"]), "");
    }
    let offers = linux.state_dir().join("offers");
    assert!(!offers.read_dir().is_ok_and(|mut devices| {
        devices.any(|device| device.unwrap().path().read_dir().unwrap().count() != 0)
    }));
}
