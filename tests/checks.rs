#![cfg(target_os = "linux")]

use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Process(Child);
impl Process {
    fn finish(&mut self) -> Output {
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "coordinator command timed out");
            thread::sleep(Duration::from_millis(20));
        }
        let stdout = self.0.stdout.take();
        let stderr = self.0.stderr.take();
        use std::io::Read;
        let mut output = Output {
            status: self.0.wait().unwrap(),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        if let Some(mut stream) = stdout {
            stream.read_to_end(&mut output.stdout).unwrap();
        }
        if let Some(mut stream) = stderr {
            stream.read_to_end(&mut output.stderr).unwrap();
        }
        output
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Native {
    directory: tempfile::TempDir,
    repo: PathBuf,
    bin: PathBuf,
    owners: Vec<Process>,
}
impl Native {
    fn new() -> Self {
        let directory = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let repo = directory.path().join("native project");
        let bin = directory.path().join("bin");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&bin).unwrap();
        let git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|path| path.join("git"))
            .find(|path| path.is_file())
            .unwrap()
            .canonicalize()
            .unwrap();
        std::os::unix::fs::symlink(git, bin.join("git")).unwrap();
        let mut native = Self {
            directory,
            repo,
            bin,
            owners: vec![],
        };
        for args in [
            vec!["init", "--initial-branch=main"],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@localhost",
                "commit",
                "--allow-empty",
                "-m",
                "native fixture",
            ],
        ] {
            let output = native.base("git").args(args).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        for _ in 0..4 {
            native.owners.push(Process(
                Command::new("/bin/sleep").arg("120").spawn().unwrap(),
            ));
        }
        native
    }
    fn base(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.repo)
            .env("PATH", &self.bin)
            .env("HOME", self.directory.path())
            .env("XDG_STATE_HOME", self.directory.path().join("state"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for key in [
            "CRIT_WINDOW_PID",
            "CRIT_PANE_PID",
            "CRIT_AGENT_PID",
            "CRIT_SESSION",
            "CRIT_CHECK_LOCK_FD",
        ] {
            command.env_remove(key);
        }
        command
    }
    fn command(&self, owner: usize, action: &str) -> Command {
        let mut command = self.base(env!("CARGO_BIN_EXE_crit"));
        command
            .env("CRIT_NO_SELF_UPDATE", "1")
            .args(["check", action])
            .env("CRIT_WINDOW_PID", std::process::id().to_string())
            .env("CRIT_AGENT_PID", self.owners[owner].0.id().to_string())
            .env("CRIT_SESSION", (owner + 1).to_string());
        command
    }
    fn spawn(&self, owner: usize, action: &str) -> Process {
        Process(
            self.command(owner, action)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }
    fn call(&self, owner: usize, action: &str) -> Value {
        let output = self.spawn(owner, action).finish();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn until(&self, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let view = self.call(0, "status");
            if predicate(&view) {
                return view;
            }
            assert!(
                Instant::now() < deadline,
                "unexpected coordinator state: {view}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        for owner in &mut self.owners {
            let _ = owner.0.kill();
            let _ = owner.0.wait();
        }
        // Keep the durable state and checkout available until guardian cleanup.
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let output = self.command(0, "status").output();
            if let Ok(output) = output
                && let Ok(view) = serde_json::from_slice::<Value>(&output.stdout)
                && (view.is_null() || view["phase"] == "stopped" || view["phase"] == "blocked")
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn native_turns_supervise_exec_and_preserve_fifo_cancellation_and_owner_death_without_docker() {
    let mut native = Native::new();
    assert!(!native.bin.join("docker").exists());
    let first = native.call(0, "acquire");
    assert_eq!(first["phase"], "active");
    assert_eq!(first["environment"]["services"], serde_json::json!([]));
    use sha2::{Digest, Sha256};
    let common = native.repo.join(".git").canonicalize().unwrap();
    let project = format!(
        "crit-project-{:x}",
        Sha256::digest(common.as_os_str().as_encoded_bytes())
    );
    assert_eq!(first["environment"]["project"], project);
    let executed = native
        .command(0, "exec")
        .args(["--", "/bin/sh", "-c", "printf real-command-executed"])
        .output()
        .unwrap();
    assert!(
        executed.status.success(),
        "{}",
        String::from_utf8_lossy(&executed.stderr)
    );
    assert_eq!(executed.stdout, b"real-command-executed");
    for _ in 0..8 {
        assert!(
            native
                .command(0, "exec")
                .args(["--", "/bin/true"])
                .status()
                .unwrap()
                .success()
        );
    }
    let ledger: Vec<(u32, u64)> = serde_json::from_slice(
        &fs::read(
            native
                .directory
                .path()
                .join("state/crit/checks")
                .join(&project)
                .join("execs.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        ledger.len(),
        1,
        "completed commands must not accumulate in the turn journal"
    );
    use std::os::fd::AsRawFd;
    let project_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            native
                .directory
                .path()
                .join("state/crit/check-compose")
                .join(&project)
                .join("project.lock"),
        )
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(project_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EWOULDBLOCK)
    );

    let mut second = native.spawn(1, "acquire");
    native.until(|v| v["queue"].as_array().is_some_and(|q| q.len() == 1));
    let mut cancelled = native.spawn(2, "acquire");
    native.until(|v| v["queue"].as_array().is_some_and(|q| q.len() == 2));
    let queued = native.call(3, "request");
    assert_eq!(
        queued["queue"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["owner"]["session"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![2, 3, 4]
    );
    native.call(2, "cancel");
    let cancelled_output = cancelled.finish();
    assert!(!cancelled_output.status.success());
    assert!(String::from_utf8_lossy(&cancelled_output.stderr).contains("cancelled"));
    assert!(second.0.try_wait().unwrap().is_none());

    // A queued owner cannot run even a harmless command through the supervisor.
    let denied = native
        .command(1, "exec")
        .args(["--", "/bin/true"])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    let mut command = native.command(0, "exec");
    command.args([
        "--",
        "/bin/sh",
        "-c",
        "printf '%s\\n' \"$$\" > supervised.pid; pwd > supervised.cwd; exec /bin/sleep 120",
    ]);
    let mut execution = Process(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    native.until(|_| {
        native.repo.join("supervised.pid").is_file() && native.repo.join("supervised.cwd").is_file()
    });
    assert_eq!(
        fs::read_to_string(native.repo.join("supervised.cwd"))
            .unwrap()
            .trim(),
        native.repo.to_str().unwrap()
    );
    let supervised: u32 = fs::read_to_string(native.repo.join("supervised.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    native.call(0, "release");
    assert!(!execution.finish().status.success());
    assert!(!PathBuf::from(format!("/proc/{supervised}")).exists());
    let second_output = second.finish();
    assert!(
        second_output.status.success(),
        "{}",
        String::from_utf8_lossy(&second_output.stderr)
    );
    let second_view: Value = serde_json::from_slice(&second_output.stdout).unwrap();
    assert_eq!(second_view["active"]["owner"]["session"], 2);
    assert_eq!(second_view["queue"][0]["owner"]["session"], 4);

    // Losing the actual owner process releases the same turn without a client release.
    native.owners[1].0.kill().unwrap();
    native.owners[1].0.wait().unwrap();
    native.until(|v| v["phase"] == "active" && v["active"]["owner"]["session"] == 4);
    let last = native.call(3, "release");
    assert!(last["active"].is_null());
    let stopped = native.until(|v| v["phase"] == "stopped");
    assert!(stopped["queue"].as_array().unwrap().is_empty());
    assert!(stopped["environment"].is_null());
    let deadline = Instant::now() + Duration::from_secs(15);
    while unsafe { libc::flock(project_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        assert!(
            Instant::now() < deadline,
            "guardian retained the lifecycle lock after queue drain"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn automatic_release_ignores_reused_window_pid_but_reports_current_owner_cleanup_failure() {
    let native = Native::new();
    let window = std::process::id();
    let stat = fs::read_to_string(format!("/proc/{window}/stat")).unwrap();
    let window_start: u64 = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let directory = native
        .directory
        .path()
        .join("state/crit/checks/old-project");
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("view.json");
    let mut entry = serde_json::json!({
        "owner": {
            "window": window, "window_start": window_start + 1,
            "session": 1, "pid": native.owners[0].0.id(), "start": 0
        },
        "worktree": native.repo, "branch": "main", "revision": "",
        "automatic": true
    });
    for queued in [false, true] {
        let view = serde_json::json!({
            "project": native.repo.join(".git"), "phase": "blocked",
            "active": if queued { Value::Null } else { entry.clone() },
            "queue": if queued { vec![entry.clone()] } else { vec![] },
            "environment": null, "error": "previous runtime cleanup failed"
        });
        let persisted = serde_json::to_vec(&view).unwrap();
        fs::write(&path, &persisted).unwrap();
        let output = native
            .command(0, "release")
            .arg("--automatic")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            persisted,
            "old state must be preserved"
        );
    }

    entry["owner"]["window_start"] = window_start.into();
    // A corrupt sibling must not prevent cleanup from reaching this owner's project.
    let broken = directory.with_file_name("broken-project");
    fs::create_dir(&broken).unwrap();
    fs::write(broken.join("view.json"), "{").unwrap();
    fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "project": native.repo.join(".git"), "phase": "blocked",
            "active": entry, "queue": [], "environment": null, "error": null
        }))
        .unwrap(),
    )
    .unwrap();
    let output = native
        .command(0, "release")
        .arg("--automatic")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("broken-project"));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("check coordinator absent; runtime cleanup is uncertain")
    );
}

#[test]
fn malformed_configuration_cannot_become_a_native_turn() {
    let native = Native::new();
    fs::write(native.repo.join("crit.toml"), "[checks\n").unwrap();
    let result = native.spawn(0, "acquire").finish();
    assert!(!result.status.success());
    let view = native.call(0, "status");
    assert_ne!(view["phase"], "active");
    assert!(view["environment"].is_null());
    let marker = native.repo.join("unauthorized-command");
    let execution = native
        .command(0, "exec")
        .args(["--", "/usr/bin/touch"])
        .arg(&marker)
        .output()
        .unwrap();
    assert!(!execution.status.success());
    assert!(
        !marker.exists(),
        "rejected configuration authorized command execution"
    );
}

#[test]
fn worker_failure_and_missing_exec_transport_report_durable_cause() {
    let native = Native::new();
    use sha2::{Digest, Sha256};
    let common = native.repo.join(".git").canonicalize().unwrap();
    let project = format!(
        "crit-project-{:x}",
        Sha256::digest(common.as_os_str().as_encoded_bytes())
    );
    let directory = native
        .directory
        .path()
        .join("state/crit/checks")
        .join(project);
    fs::create_dir_all(&directory).unwrap();
    // This fails in the real coordinator before it can bind the listener.
    fs::write(
        directory.join("execs.json"),
        "invalid persisted command identities",
    )
    .unwrap();
    let acquired = native.spawn(0, "acquire").finish();
    assert!(!acquired.status.success());
    let view = native.call(0, "status");
    assert_eq!(view["phase"], "blocked");
    let cause = view["error"].as_str().unwrap();
    assert!(cause.contains("coordinator failed"), "{cause}");
    assert!(cause.contains("expected value"), "{cause}");
    let marker = native.repo.join("must-not-execute");
    let execution = native
        .command(0, "exec")
        .args(["--", "/usr/bin/touch"])
        .arg(&marker)
        .output()
        .unwrap();
    assert!(!execution.status.success());
    let stderr = String::from_utf8_lossy(&execution.stderr);
    assert!(stderr.contains("check coordinator unavailable"), "{stderr}");
    assert!(stderr.contains("coordinator failed"), "{stderr}");
    assert!(!marker.exists());
    assert_eq!(native.call(0, "status")["error"], view["error"]);
}

#[test]
fn native_checkout_does_not_skip_prior_compose_resource_recovery() {
    let native = Native::new();
    use sha2::{Digest, Sha256};
    let common = native.repo.join(".git").canonicalize().unwrap();
    let project = format!(
        "crit-project-{:x}",
        Sha256::digest(common.as_os_str().as_encoded_bytes())
    );
    let directory = native
        .directory
        .path()
        .join("state/crit/check-compose")
        .join(project);
    fs::create_dir_all(&directory).unwrap();
    let manifest = directory.join("compose.json");
    // A durable Compose owner survives removal of the checkout's Compose file.
    // With no Docker installed, reconciliation cannot establish safe cleanup.
    fs::write(
        &manifest,
        serde_json::to_vec(&serde_json::json!({
            "x-crit": {"repository": common, "worktree": native.repo},
            "services": {}
        }))
        .unwrap(),
    )
    .unwrap();
    let result = native.spawn(0, "acquire").finish();
    assert!(!result.status.success());
    let blocked = native.until(|v| v["phase"] == "blocked");
    assert!(blocked["environment"].is_null());
    assert!(
        blocked["error"]
            .as_str()
            .unwrap()
            .contains("recovery failed")
    );
    assert!(
        manifest.is_file(),
        "failed cleanup must retain its durable authority"
    );
}
