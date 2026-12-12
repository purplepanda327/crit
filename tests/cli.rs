use std::{fs, process::Command};

fn crit() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crit"));
    command.env("CRIT_NO_SELF_UPDATE", "1");
    command
}

#[test]
fn clear_preserves_unidentified_directories_and_reports_incomplete_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let sandbox = temp.path().join("scratch");
    let unknown = sandbox.join("unknown-0123456789abcdef01234567");
    fs::create_dir_all(&unknown).unwrap();
    fs::write(unknown.join("important"), "not identified as Crit scratch").unwrap();
    let helper = sandbox.join("helper-download");
    fs::write(&helper, "temporary").unwrap();
    let output = crit()
        .args(["sandbox", "clean", "--all"])
        .env("CRIT_SANDBOX", &sandbox)
        .env("XDG_STATE_HOME", temp.path().join("state"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        fs::read_to_string(unknown.join("important")).unwrap(),
        "not identified as Crit scratch"
    );
    assert!(!helper.exists());
}

#[test]
fn relative_xdg_state_does_not_write_runtime_files_into_the_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let output = Command::new("git").arg("init").arg(&repo).output().unwrap();
    assert!(output.status.success());
    let run = |args: &[&str]| {
        let output = crit()
            .current_dir(&repo)
            .args(args)
            .env("HOME", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("XDG_STATE_HOME", "relative-state")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&["link", "init", "--work"]);
    run(&["link", "invite", "peer"]);
    let state = temp.path().join(".local/state/crit");
    assert!(
        fs::read_dir(state.join("link"))
            .unwrap()
            .flatten()
            .any(|e| e.path().join("invites.json").is_file())
    );
    #[cfg(target_os = "linux")]
    {
        run(&["check", "status"]);
        assert!(state.join("checks").is_dir());
    }
    assert!(!repo.join("relative-state").exists());
}

#[test]
fn missing_checkout_removal_preserves_uncertain_runtime_and_moved_source() {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let checkout = temp.path().join("checkout");
    let preserved = temp.path().join("preserved");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@localhost",
        "commit",
        "--allow-empty",
        "-qm",
        "init",
    ]);
    git(&[
        "worktree",
        "add",
        "-b",
        "linked",
        checkout.to_str().unwrap(),
    ]);
    fs::write(checkout.join("kept"), "moved checkout data").unwrap();
    fs::rename(&checkout, &preserved).unwrap();
    let common = repo.join(".git").canonicalize().unwrap();
    let project = format!(
        "crit-project-{:x}",
        Sha256::digest(common.as_os_str().as_encoded_bytes())
    );
    let state = temp.path().join("state");
    let view = state.join("crit/checks").join(project).join("view.json");
    fs::create_dir_all(view.parent().unwrap()).unwrap();
    let mut snapshot = serde_json::json!({
        "project": common, "phase": "blocked", "active": null,
        "queue": [], "environment": null, "error": "cleanup uncertain"
    });
    fs::write(&view, snapshot.to_string()).unwrap();
    let remove = || {
        crit()
            .args(["worktree", "remove"])
            .arg(&checkout)
            .arg("--repo")
            .arg(&repo)
            .env("XDG_STATE_HOME", &state)
            .output()
            .unwrap()
    };
    assert!(!remove().status.success());
    snapshot["phase"] = serde_json::json!("stopped");
    fs::write(&view, snapshot.to_string()).unwrap();
    let output = remove();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8(git(&["worktree", "list", "--porcelain"]).stdout)
            .unwrap()
            .contains(checkout.to_str().unwrap())
    );
    assert_eq!(
        fs::read_to_string(preserved.join("kept")).unwrap(),
        "moved checkout data"
    );
}

#[test]
fn explicit_agent_uses_the_active_profiles_settings() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        crit()
            .args(args)
            .env("XDG_CONFIG_HOME", dir.path())
            .output()
            .unwrap()
    };
    let config = dir.path().join("crit/settings.json");
    fs::create_dir(config.parent().unwrap()).unwrap();
    fs::write(&config, r#"{"enabled":["opencode"]}"#).unwrap();
    for agent in ["omp", "codex", "claude", "gemini"] {
        let output = run(&["--agent", agent]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("disabled in this profile"));
    }
    // Unrelated CLI commands still work if this profile's settings need repair.
    fs::write(&config, "invalid").unwrap();
    assert!(run(&["keys"]).status.success());
}

#[test]
fn persistent_workspace_cli_rejects_nested_or_malformed_launches_before_starting_tmux() {
    let profile = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        crit()
            .env_clear()
            .env("CRIT_NO_SELF_UPDATE", "1")
            .env("HOME", profile.path())
            .env("PATH", profile.path())
            .env("CRIT_WINDOW_PID", "123")
            .env("CRIT_SESSION", "1")
            .env("CRIT_PANE_PID", unsafe { libc::getsid(0) }.to_string())
            .args(args)
            .output()
            .unwrap()
    };
    for (args, expected) in [
        (&["attach"][..], "a Crit pane is already open"),
        (&["attach", "--agent", "no-such-agent"], "unsupported agent"),
        (&["attach", "--agent-cpu", "150"], "1 to 100"),
        (&["attach", "--repo"], "--repo needs a value"),
        (&["detach", "--fresh"], "takes no arguments"),
        (&["detach"], "no attached Crit viewers"),
    ] {
        let output = run(args);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "{args:?}: {error}");
    }
    assert!(run(&["attach", "--help"]).status.success());
    assert!(run(&["detach", "--help"]).status.success());
    assert_eq!(fs::read_dir(profile.path()).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn native_window_help_and_theme_validation_work_without_a_display_or_python() {
    let run = |args: &[&str]| {
        crit()
            .env_clear()
            .env("CRIT_NO_SELF_UPDATE", "1")
            .env("PATH", "")
            .arg("desktop")
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["--help"]).status.success());
    for args in [&["--theme"][..], &["--theme", "unknown"]] {
        let output = run(args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("dark or light"));
    }
}

#[test]
fn project_compose_output_checks_the_checkout_and_follows_only_its_container_ids() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("project");
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("compose.yaml"), "services: {}\n").unwrap();
    let docker = temp.path().join("docker");
    fs::write(&docker, r#"#!/bin/sh
case "$1" in
    compose) cat rows.json ;;
    logs)
        test "$2 $3 $4 $5" = '--follow --tail 512 --' || exit 41
        case "$6" in
            aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa) echo stdout-a; echo stderr-a >&2 ;;
            bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb) echo stdout-b; echo stderr-b >&2 ;;
            *) exit 42 ;;
        esac ;;
    *) exit 43 ;;
esac
"#).unwrap();
    fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(temp.path().to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let run = |args: &[&str]| {
        crit()
            .current_dir(&cwd)
            .env("PATH", &path)
            .arg("__compose-project")
            .args(args)
            .output()
            .unwrap()
    };
    let rows = cwd.join("rows.json");
    fs::write(&rows, "[]").unwrap();
    assert!(run(&["status"]).status.success());
    assert!(
        String::from_utf8(run(&["logs", "web"]).stdout)
            .unwrap()
            .contains("No containers")
    );
    for (dir, own) in [(&cwd, true), (&temp.path().join("other"), false)] {
        let row = |service: &str, id: &str| {
            serde_json::json!({"ID":id.repeat(64),"Name":service,
            "Service":service,"Command":"serve --port 80","Status":"Up","Labels":{"com.docker.compose.project.working_dir":dir}})
        };
        fs::write(
            &rows,
            serde_json::to_vec(&[row("web", "a"), row("db", "b")]).unwrap(),
        )
        .unwrap();
        let status = run(&["status"]);
        let logs = run(&["logs"]);
        let web = run(&["logs", "web"]);
        for result in [&status, &logs, &web] {
            assert_eq!(result.status.success(), own, "{:?}", result);
            if !own {
                assert!(result.stdout.is_empty());
                assert!(String::from_utf8_lossy(&result.stderr).contains("other"));
            }
        }
        if own {
            let table = String::from_utf8(status.stdout).unwrap();
            assert!(table.lines().next().unwrap().contains("COMMAND"));
            assert!(table.contains("web") && table.contains("serve --port 80"));
            let combined = String::from_utf8(logs.stdout).unwrap();
            for record in [
                "web | stdout-a",
                "web | stderr-a",
                "db | stdout-b",
                "db | stderr-b",
            ] {
                assert!(combined.contains(record), "{combined}");
            }
            assert_eq!(web.stdout, b"stdout-a\n");
            assert_eq!(web.stderr, b"stderr-a\n");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn builtin_update_watchdog_reaps_adopted_processes_and_preserves_exit_status() {
    let dir = tempfile::tempdir().unwrap();
    let run = |deadline: &str, script: &str| {
        crit()
            .current_dir(dir.path())
            .args(["__update-watchdog", deadline, "80", "/bin/sh", "-c", script])
            .status()
            .unwrap()
            .code()
    };

    let started = std::time::Instant::now();
    assert_eq!(
        run("5000", "(/bin/sleep 0.05; echo ok > done) & exit 23"),
        Some(23)
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "completed installer waited for the watchdog deadline"
    );
    assert!(dir.path().join("done").exists());

    // The waiting installer traps TERM. Its nested helper needs the same signal
    // to save its progress before either is forcibly stopped.
    fs::write(
        dir.path().join("helper.sh"),
        r#"trap 'echo saved > marker; exit 0' TERM
while :; do /bin/sleep 2; done"#,
    )
    .unwrap();
    assert_eq!(run("300", r#"trap ':' TERM; /bin/sh helper.sh"#), Some(124));
    assert_eq!(
        fs::read_to_string(dir.path().join("marker")).unwrap(),
        "saved\n"
    );

    let started = std::time::Instant::now();
    assert_eq!(
        run(
            "300",
            "(trap '' TERM; exec /bin/sleep 8) & echo $! > pid; exit 0"
        ),
        Some(124)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    let child = fs::read_to_string(dir.path().join("pid")).unwrap();
    assert!(!std::path::Path::new("/proc").join(child.trim()).exists());
}
