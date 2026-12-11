use super::*;

#[test]
fn only_the_mutually_trusted_work_pair_can_view_and_move_the_air_work_chat() {
    const CHAT: &str = "0190a7c4-3b1e-4c55-9f6a-2d1b6f0c8e33";
    let temp = tempfile::tempdir().unwrap();
    let air = Profile::new(temp.path(), "air");
    let work = Profile::new(temp.path(), "workbox");
    let personal = Profile::new(temp.path(), "linux");
    air.ok(&["init"]);
    work.ok(&["init", "--work"]);
    personal.ok(&["init"]);
    pair(&air, &personal, "Linux", "Air");
    pair(&air, &work, "Workbox", "Air");
    air.ok(&["trust-work", "Workbox"]);
    work.ok(&["trust-work", "Air"]);

    let here = air.home.join("work-project");
    let there = work.home.join("work-project");
    // Even a personal checkout with the same Git root gets no work contents.
    let public = personal.home.join("public-base");
    fs::create_dir_all(&here).unwrap();
    git(&here, &["init", "-q", "-b", "main"]);
    git(
        &here,
        &["commit", "-q", "--allow-empty", "-m", "fixture base"],
    );
    for path in [&there, &public] {
        git(&here, &["clone", "-q", ".", path.to_str().unwrap()]);
    }
    let here = here.canonicalize().unwrap();
    let there = there.canonicalize().unwrap();
    air.ok(&["project", "--work", here.to_str().unwrap()]);
    work.ok(&["project", there.to_str().unwrap()]);
    personal.ok(&["project", public.to_str().unwrap()]);
    seed_idle_claude(&air, &here, Some(CHAT));
    seed_idle_claude(&work, &there, None);
    Window::seed(&personal, &public, "shell");
    let marker = "disposable work checkout and transcript fixture";
    fs::write(here.join("note.txt"), marker).unwrap();
    git(&here, &["add", "note.txt"]);
    git(&here, &["commit", "-q", "-m", "fixture work change"]);
    let patience = Duration::from_secs(30);
    let mut owner = Window::open(&air);
    owner.drive(b"", "claude ready on air");
    let mut approved = Window::open(&work);
    approved.drive(b"", "LOCAL_SHELL>");
    let mut ordinary = Window::open(&personal);
    ordinary.drive(b"", "LOCAL_SHELL>");
    await_status(&work, &format!("  Air: {}", here.display()));
    await_status(&air, &format!("  Workbox: {}", there.display()));
    let status = await_status(&personal, "Air · idle");
    assert!(!status.contains(here.to_str().unwrap()), "{status}");
    let job = status
        .lines()
        .find(|line| line.contains("Air · idle"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let device = air.config()["device"].as_str().unwrap().to_owned();
    let view = personal.run(&["view", &device, job]);
    assert!(!view.status.success());
    assert!(
        String::from_utf8_lossy(&view.stderr).contains("Work jobs stay on approved devices"),
        "{view:?}"
    );
    let transfer = send(&air, &here, "Linux");
    assert!(!transfer.status.success(), "{transfer:?}");
    assert!(!public.join("note.txt").exists());
    ordinary.drive(b"\x1bOQ", "Status only");
    ordinary.offload_unavailable(b"\r", "Status only");
    ordinary.close_offload();
    assert!(launches(&personal).is_empty());

    // Workbox can type into the live Air process through its chat tab.
    approved.wait_for_frame(b"", "Air work chat", patience, |screen| {
        Window::top_row(screen).contains("Air [Work]").then_some(())
    });
    approved.click_top("Air [Work]");
    approved.drive_within(b"", marker, patience);
    approved.drive(b"from-workbox\r", "air reply #1: from-workbox");
    owner.drive(b"", "air reply #1: from-workbox");
    assert!(launches(&work).is_empty());

    // Fetching the job transfers both its checkout and its identified conversation.
    approved.drive(b"\x1bOQ", "Offload here");
    approved.drive(b"\r", "Move this job from Air to this device?");
    approved.send(b"y");
    eventually("Workbox never resumed the Air conversation", || {
        launches(&work) == [format!("resume {CHAT}")]
    });
    assert_eq!(fs::read_to_string(there.join("note.txt")).unwrap(), marker);
    assert_eq!(claude_turn(&work, &there, CHAT)["cwd"], json!(there));
    assert!(!public.join("note.txt").exists());
    assert!(!claude_chats(&personal, &public).exists());

    // The original owner can immediately open and use the job on its work peer.
    await_status(&air, "Workbox · ");
    owner.wait_for_frame(b"", "Workbox chat", patience, |screen| {
        Window::top_row(screen)
            .contains("Workbox [Work]")
            .then_some(())
    });
    owner.click_top("Workbox [Work]");
    owner.drive_within(b"", "claude ready on workbox", patience);
    owner.drive(b"from-air\r", "workbox reply #1: from-air");
    assert_eq!(launches(&air), [format!("resume {CHAT}")]);

    fs::write(there.join("note.txt"), "return trip").unwrap();
    owner.drive(b"\x1bOQ", "Offload here");
    owner.drive(b"\r", "Move this job from Workbox to this device?");
    owner.send(b"y");
    eventually("the returning work chat never resumed on the Air", || {
        launches(&air) == [format!("resume {CHAT}"), format!("resume {CHAT}")]
    });
    assert_eq!(
        fs::read_to_string(here.join("note.txt")).unwrap(),
        "return trip"
    );
    assert_eq!(claude_turn(&air, &here, CHAT)["cwd"], json!(here));
    assert!(!public.join("note.txt").exists());
    assert!(launches(&personal).is_empty());
}
