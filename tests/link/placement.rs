use super::*;

const CHAT: &str = "0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e11";

fn terminate(window: &mut Window, signal: i32) {
    let child = window.child.as_mut().unwrap();
    let pid = child.process_id().unwrap();
    assert_eq!(unsafe { libc::kill(pid as i32, signal) }, 0);
    eventually("the signaled Crit window did not exit", || {
        child.try_wait().unwrap().is_some()
    });
    window.child = None;
}

fn inherit_count(profile: &Profile) -> usize {
    launches(profile)
        .iter()
        .filter(|line| **line == format!("resume {CHAT}"))
        .count()
}

#[test]
fn orderly_shutdown_hands_off_once_and_a_reboot_can_view_the_survivor() {
    let temp = tempfile::tempdir().unwrap();
    let desktop = Profile::new(temp.path(), "linux");
    let laptop = Profile::new(temp.path(), "mac");
    let (here, there) = linked_checkouts(&desktop, &laptop);
    seed_idle_claude(&desktop, &here, Some(CHAT));
    seed_idle_claude(&laptop, &there, None);
    let mut source = Window::open(&desktop);
    source.drive(b"", "claude ready on linux");
    let mut survivor = Window::open(&laptop);
    survivor.drive(b"", "LOCAL_SHELL>");
    await_status(&desktop, &format!("  Mac: {}", there.display()));
    // The extra window has no workspace lock. It can still hand its own eligible jobs off.
    let mut independent = Window::open_with(
        &desktop,
        25,
        160,
        &["--repo", here.to_str().unwrap(), "--agent", "shell"],
    );
    independent.drive(b"", "LOCAL_SHELL>");
    independent.drive(b"\x1b[21~", "Hand off eligible chats and quit");
    independent.click_text("Hand off eligible chats and quit");
    eventually("the independent window did not quit", || {
        independent
            .child
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_some()
    });
    independent.child = None;
    let before = await_status(&laptop, "Linux · idle");
    let id = before
        .lines()
        .find(|line| line.contains("Linux · idle"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    fs::write(here.join("note.txt"), "shutdown result\n").unwrap();

    terminate(&mut source, libc::SIGTERM);
    eventually("the standby did not inherit the saved conversation", || {
        inherit_count(&laptop) == 1
    });
    assert_eq!(
        fs::read_to_string(there.join("note.txt")).unwrap(),
        "shutdown result\n"
    );
    let mut back = Window::open(&desktop);
    back.drive(b"", "LOCAL_SHELL>");
    // A reconnect can see the pending receipt before the next heartbeat confirms installation.
    let inherited = format!("{id} Mac · idle: claude (inherited)");
    let missing = format!("the returning source did not see {inherited}");
    eventually(&missing, || {
        let status = desktop.ok(&["status"]);
        status.lines().any(|line| line == inherited)
    });
    assert_eq!(
        inherit_count(&desktop),
        1,
        "the returning source restarted a released chat"
    );
}

#[test]
fn lost_owner_does_not_replay_its_turn_and_standby_can_start_new_work_locally() {
    let temp = tempfile::tempdir().unwrap();
    let desktop = Profile::new(temp.path(), "linux");
    let laptop = Profile::new(temp.path(), "mac");
    let (here, there) = linked_checkouts(&desktop, &laptop);
    seed_idle_claude(&desktop, &here, Some(CHAT));
    seed_idle_claude(&laptop, &there, None);
    let mut owner = Window::open(&desktop);
    owner.drive(b"", "claude ready on linux");
    let mut standby = Window::open(&laptop);
    standby.drive(b"", "LOCAL_SHELL>");
    await_status(&laptop, "Linux · idle");
    await_status(&laptop, &format!("  Linux: {}", here.display()));
    // Literal power loss in this test is modeled by killing only the disposable Crit owner.
    terminate(&mut owner, libc::SIGKILL);
    let capacity = laptop.state_dir().join("capacity").join(format!(
        "{}.json",
        desktop.config()["device"].as_str().unwrap()
    ));
    eventually(
        "socket-only peer still advertised execution capacity",
        || {
            fs::read(&capacity)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|v| v["cpus"] == 0)
        },
    );
    standby.drive(b"\x1b[116;6u", "This checkout · automatic host");
    standby.drive(b"\r", "claude ready on mac");
    assert_eq!(launches(&laptop), ["fresh"]);
    assert_eq!(inherit_count(&desktop), 1);
}

#[test]
fn active_claude_turn_on_shutdown_gets_one_continuation_even_after_receiver_restart() {
    let temp = tempfile::tempdir().unwrap();
    let desktop = Profile::new(temp.path(), "linux");
    let laptop = Profile::new(temp.path(), "mac");
    let (here, there) = linked_checkouts(&desktop, &laptop);
    seed_idle_claude(&desktop, &here, Some(CHAT));
    seed_idle_claude(&laptop, &there, None);
    let source_cli = desktop.home.join("bin/claude");
    let stub = fs::read_to_string(&source_cli)
        .unwrap()
        .replace("state=idle", "state=working");
    fs::write(source_cli, stub).unwrap();
    let receiving_cli = laptop.home.join("bin/claude");
    let stub = fs::read_to_string(&receiving_cli).unwrap().replace(
        "identity=fresh", "for arg do case \"$arg\" in *'unfinished task'*) echo once >> \"$HOME/continued\";; esac; done\nidentity=fresh");
    fs::write(receiving_cli, stub).unwrap();

    let mut source = Window::open(&desktop);
    source.drive(b"", "claude ready on linux");
    let mut standby = Window::open(&laptop);
    standby.drive(b"", "LOCAL_SHELL>");
    await_status(&laptop, "Linux · running");
    await_status(&desktop, &format!("  Mac: {}", there.display()));
    source.drive(b"\x1b[21~", "Hand off eligible chats and quit");
    source.send(b"m");
    eventually(
        "the source did not finish handing off before quitting",
        || source.child.as_mut().unwrap().try_wait().unwrap().is_some(),
    );
    source.child = None;
    let count = || {
        fs::read_to_string(laptop.home.join("continued"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    eventually("interrupted turn did not continue", || count() == 1);
    terminate(&mut standby, libc::SIGKILL);
    let _again = Window::open(&laptop);
    eventually("receiver did not restore its inherited job", || {
        inherit_count(&laptop) == 2
    });
    assert_eq!(count(), 1);
}

#[test]
fn automatic_placement_offloads_a_busy_laptop_and_returns_an_interactive_terminal() {
    let temp = tempfile::tempdir().unwrap();
    let desktop = Profile::new(temp.path(), "linux");
    let laptop = Profile::new(temp.path(), "mac");
    let (here, there) = linked_checkouts(&desktop, &laptop);
    seed_idle_claude(&desktop, &here, None);
    seed_idle_claude(&laptop, &there, Some(CHAT));
    let binary = laptop.home.join("bin/claude");
    fs::write(
        &binary,
        fs::read_to_string(&binary)
            .unwrap()
            .replace("state=idle", "state=working"),
    )
    .unwrap();
    fs::write(there.join("note.txt"), "job input\n").unwrap();
    let mut host = Window::open(&desktop);
    host.drive(b"", "LOCAL_SHELL>");
    let mut client = Window::open(&laptop);
    client.drive(b"", "claude ready on mac");
    await_status(&laptop, &format!("  Linux: {}", here.display()));
    await_status(&desktop, "Mac · running");
    client.drive(b"\x1b[116;6u", "This checkout · automatic host");
    client.drive_within(b"\r", "claude ready on linux", Duration::from_secs(30));
    client.drive(b"", "checkout note: job input");
    client.drive(b"result\r", "linux reply #1: result");
    assert_eq!(launches(&desktop), ["fresh"]);
    assert_eq!(inherit_count(&laptop), 1);
}
