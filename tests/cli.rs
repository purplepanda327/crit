use std::{fs, process::Command};

#[test]
fn clear_preserves_unidentified_directories_and_reports_incomplete_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let sandbox = temp.path().join("scratch");
    let unknown = sandbox.join("unknown-0123456789abcdef01234567");
    fs::create_dir_all(&unknown).unwrap();
    fs::write(unknown.join("important"), "not identified as Crit scratch").unwrap();
    let helper = sandbox.join("helper-download");
    fs::write(&helper, "temporary").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_crit"))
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
    let output = Command::new(env!("CARGO_BIN_EXE_crit"))
        .current_dir(&repo)
        .args(["check", "status"])
        .env("HOME", temp.path())
        .env("XDG_STATE_HOME", "relative-state")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!repo.join("relative-state").exists());
    assert!(temp.path().join(".local/state/crit/checks").is_dir());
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
        Command::new(env!("CARGO_BIN_EXE_crit"))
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
