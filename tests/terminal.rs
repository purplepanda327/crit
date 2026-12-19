use portable_pty::{CommandBuilder, PtySize};
use std::{
    io::Write,
    process::Command,
    sync::mpsc,
    time::{Duration, Instant},
};

mod pty;

#[test]
fn pty_reader_emits_synchronized_frames_and_immediate_unframed_output() {
    use std::io::{self, Read};

    // Each send supplies exactly one read. The stream stays open while the
    // test waits for output, including unframed bytes and consecutive draws.
    struct Reads(mpsc::Receiver<io::Result<&'static [u8]>>);
    impl Read for Reads {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let chunk = self.0.recv().unwrap_or(Ok(&[]))?;
            buf[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        }
    }

    let (input, reads) = mpsc::channel();
    let output = pty::frames(Reads(reads));
    let write = |bytes: &'static [u8]| input.send(Ok(bytes)).unwrap();
    let next = || output.recv_timeout(Duration::from_secs(5)).unwrap();
    write(b"\x1b]10;?\x07\x1b[?20");
    assert_eq!(next(), b"\x1b]10;?\x07");
    write(b"26x\x1b[?2026l");
    assert_eq!(next(), b"\x1b[?2026x\x1b[?2026l");

    for byte in b"\x1b[?2026hfirst\x1b[?2026l".chunks(1) {
        write(byte);
        input.send(Err(io::ErrorKind::Interrupted.into())).unwrap();
    }
    assert_eq!(next(), b"\x1b[?2026hfirst\x1b[?2026l");
    write(b"plain\x1b[?2026hsecond\x1b[?2026l\x1b[?2026hthird\x1b[?2026l[detached]\x1b[?");
    for expected in [
        b"plain".as_slice(),
        b"\x1b[?2026hsecond\x1b[?2026l",
        b"\x1b[?2026hthird\x1b[?2026l",
        b"[detached]",
    ] {
        assert_eq!(next(), expected);
    }
    drop(input);
    assert_eq!(next(), b"\x1b[?");
    assert!(output.recv().is_err());
}

#[test]
fn pty_reader_delivers_an_unclosed_frame_at_eof() {
    let mut frame = b"\x1b[?2026h".to_vec();
    frame.extend(std::iter::repeat_n(b'x', 20_000));
    frame.extend_from_slice(b"\x1b[?2026");
    let updates: Vec<_> = pty::frames(std::io::Cursor::new(frame.clone()))
        .into_iter()
        .collect();
    assert_eq!(updates, [frame]);
}

struct ChildGuard(Box<dyn portable_pty::Child + Send + Sync>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[track_caller]
fn drive_until(
    writer: &mut impl Write,
    rx: &mpsc::Receiver<Vec<u8>>,
    screen: &mut vt100::Parser,
    input: &[u8],
    ready: impl Fn(&str) -> bool,
) {
    drive_screen_until(writer, rx, screen, input, |frame| ready(&frame.contents()));
}

#[track_caller]
fn drive_screen_until(
    writer: &mut impl Write,
    rx: &mpsc::Receiver<Vec<u8>>,
    screen: &mut vt100::Parser,
    input: &[u8],
    ready: impl Fn(&vt100::Screen) -> bool,
) {
    let caller = std::panic::Location::caller();
    writer.write_all(input).unwrap();
    writer.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if ready(screen.screen()) {
            return;
        }
        let bytes = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| {
                panic!(
                    "terminal interaction at {caller} did not complete: {error}\n{}",
                    screen.screen().contents()
                )
            });
        screen.process(&bytes);
    }
}

fn selected_workspace(screen: &vt100::Screen, title: &str) -> bool {
    screen.rows(0, screen.size().1).next().is_some_and(|tabs| {
        tabs.split_once('▎')
            .is_some_and(|(_, active)| active.trim_start().starts_with(title))
    })
}

fn agent_picker(contents: &str) -> bool {
    ["OMP", "OpenCode", "Terminal"]
        .iter()
        .all(|program| contents.contains(program))
}

fn new_tab_launcher(contents: &str) -> bool {
    contents.contains("New tab") && contents.contains("Home") && contents.contains("Open folder")
}

fn git_output(cwd: &std::path::Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn interactive_startup_offers_terminal_and_preserves_explicit_shell_project_selection() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("project space");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("tracked.txt"), "committed contents\n").unwrap();
    for args in [
        vec!["init", "--initial-branch=main"],
        vec!["add", "tracked.txt"],
        vec![
            "-c",
            "user.name=Crit Test",
            "-c",
            "user.email=test@localhost",
            "commit",
            "--allow-empty",
            "-m",
            "test",
        ],
    ] {
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let linked = home.path().join("linked checkout");
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "add", "-b", "feature/other"])
        .arg(&linked)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let subfolder = linked.join("nested");
    std::fs::create_dir(&subfolder).unwrap();
    std::fs::write(linked.join("tracked.txt"), "dirty linked contents\n").unwrap();
    std::fs::write(linked.join("untracked.txt"), "untracked linked contents\n").unwrap();
    let original_head = git_output(&repo, &["rev-parse", "HEAD"]);
    let sandbox = home.path().join("sandbox");

    // Never run the user's real agent updaters from a test.
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("git"))
        .find(|path| path.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    std::os::unix::fs::symlink(git, bin.join("git")).unwrap();
    for (cwd, checkout, branch, unopened_branch, direct_start) in [
        (
            repo.as_path(),
            repo.as_path(),
            "main",
            "feature/other",
            true,
        ),
        (
            subfolder.as_path(),
            linked.as_path(),
            "feature/other",
            "main",
            true,
        ),
        (home.path(), home.path(), "terminal", "main", true),
        (repo.as_path(), repo.as_path(), "terminal", "main", false),
        (
            subfolder.as_path(),
            subfolder.as_path(),
            "terminal",
            "feature/other",
            false,
        ),
        (home.path(), home.path(), "terminal", "main", false),
    ] {
        let had_git_metadata = cwd.join(".git").exists();
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_crit"));
        command.env("CRIT_NO_SELF_UPDATE", "1");
        command.arg("--no-kitty");
        command.arg("--fresh");
        if direct_start {
            command.args(["--agent", "shell"]);
        }
        command.cwd(cwd);
        command.env("SHELL", "/bin/sh");
        command.env("TERM", "xterm-256color");
        command.env("HOME", home.path());
        command.env_remove("XDG_CACHE_HOME");
        command.env_remove("XDG_CONFIG_HOME");
        command.env("PATH", &bin);
        command.env("PS1", "CRIT_TEST> ");
        command.env("XDG_RUNTIME_DIR", home.path());
        // Scratch must land in the throwaway home, never in the user's sandbox.
        command.env("CRIT_SANDBOX", &sandbox);
        let mut child = ChildGuard(pair.slave.spawn_command(command).unwrap());
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let rx = pty::frames(reader);
        let mut screen = vt100::Parser::new(24, 100, 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        // Wait for raw-mode startup, so the outer PTY does not translate CR to LF.
        while !screen.screen().alternate_screen() {
            let bytes = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("Crit did not enter the terminal UI");
            screen.process(&bytes);
        }
        if !direct_start {
            while !screen.screen().contents().contains("New terminal") {
                let bytes = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("default startup did not offer New terminal");
                screen.process(&bytes);
            }
            writer.write_all(b"\r").unwrap();
        }
        // Compare the directories in the shell; a full scratch path may wrap across PTY rows.
        let check_cwd = format!(
            "[ \"$PWD\" -ef \"$HOME/{}\" ] && printf 'runtime-%s\\n' ready\r",
            checkout.strip_prefix(home.path()).unwrap().display()
        );
        // Every pane's temp folder is its workspace's directory in the sandbox.
        let scratch = format!(
            "case \"$TMPDIR\" in '{}'/*) [ -d \"$TMPDIR\" ] && [ \"$TMP\" = \"$TMPDIR\" ] && [ \"$TEMP\" = \"$TMPDIR\" ] && printf 'scratch-%s\\n' sandboxed;; esac\r",
            sandbox.display()
        );
        for (input, marker) in [
            ("", "CRIT_TEST>"),
            (check_cwd.as_str(), "runtime-ready"),
            (scratch.as_str(), "scratch-sandboxed"),
        ] {
            writer.write_all(input.as_bytes()).unwrap();
            writer.flush().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            // The actual cwd sentinel is not present in the echoed command.
            while !screen.screen().contents().contains(marker) {
                let bytes = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!(
                            "Crit startup in {} did not reach {marker:?}: {error}\n{}",
                            cwd.display(),
                            screen.screen().contents(),
                        )
                    });
                screen.process(&bytes);
            }
        }
        let contents = screen.screen().contents();
        let tabs = contents.lines().next().unwrap();
        let workspace_title = match branch {
            "main" => "project space",
            "terminal" => checkout.file_name().unwrap().to_str().unwrap(),
            branch => branch,
        };
        assert!(
            selected_workspace(screen.screen(), workspace_title),
            "selected checkout is missing: {tabs}"
        );
        assert!(
            !tabs.contains(unopened_branch),
            "unopened worktree became a tab: {tabs}"
        );
        assert_eq!(
            cwd.join(".git").exists(),
            had_git_metadata,
            "opening a terminal must not create Git metadata",
        );
        let trees_before = git_output(&repo, &["worktree", "list", "--porcelain"]);
        for (split_key, direction) in [
            (b"\x1b[44;6u".as_slice(), "vertical"),
            (b"\x1b[46;6u".as_slice(), "horizontal"),
        ] {
            let command =
                format!("SHARED_FIRST=retained; printf 'split-%s:%s\\n' start '{direction}'\r");
            let ready = format!("split-start:{direction}");
            drive_until(&mut writer, &rx, &mut screen, command.as_bytes(), |s| {
                s.contains(&ready)
            });
            drive_until(&mut writer, &rx, &mut screen, split_key, |s| {
                s.lines().skip(1).any(|line| line.contains("shell #"))
            });
            let destination = home.path().join("shared-split-cwd");
            let command = format!(
                "SHARED_SECOND=independent; printf '%s' \"$PWD\" > '{}'; printf 'right-%s:%s\\n' '{direction}' \"$SHARED_SECOND\"\r",
                destination.display()
            );
            let ready = format!("right-{direction}:independent");
            drive_until(&mut writer, &rx, &mut screen, command.as_bytes(), |s| {
                s.contains(&ready)
            });
            assert_eq!(
                std::fs::read_to_string(&destination).unwrap(),
                checkout.canonicalize().unwrap().to_str().unwrap()
            );
            let command = format!(
                "\x1b[93;6uprintf 'left-%s:%s:%s\\n' '{direction}' \"$SHARED_FIRST\" \"${{SHARED_SECOND-unset}}\"\r"
            );
            let ready = format!("left-{direction}:retained:unset");
            drive_until(&mut writer, &rx, &mut screen, command.as_bytes(), |s| {
                s.contains(&ready)
            });
            // Close only the second session; its peer and checkout must survive.
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                b"\x1b[93;6u\x1b[119;6uy",
                |s| {
                    !s.contains("Close session")
                        && s.contains(&format!("left-{direction}:retained:unset"))
                        && !s.lines().skip(1).any(|line| line.contains("shell #"))
                },
            );
            let command = format!("printf 'kept-%s:%s\\n' '{direction}' \"$SHARED_FIRST\"\r");
            let ready = format!("kept-{direction}:retained");
            drive_until(&mut writer, &rx, &mut screen, command.as_bytes(), |s| {
                s.contains(&ready)
            });
            assert_eq!(
                git_output(&repo, &["worktree", "list", "--porcelain"]),
                trees_before
            );
            assert_eq!(cwd.join(".git").exists(), had_git_metadata);
        }
        if direct_start && cwd == repo {
            // Home launches the selected shell directly.
            let in_home = |screen: &vt100::Screen| {
                selected_workspace(screen, home.path().file_name().unwrap().to_str().unwrap())
            };
            let in_repo = |screen: &vt100::Screen| selected_workspace(screen, "project space");
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                b"\x1b[116;6u",
                new_tab_launcher,
            );
            drive_screen_until(&mut writer, &rx, &mut screen, b"\r", in_home);
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                b"HOME_TAB_TOKEN=kept; [ \"$PWD\" -ef \"$HOME\" ] && printf 'home-%s\\n' ready\r",
                |contents| contents.contains("home-ready"),
            );
            assert!(!home.path().join(".git").exists());

            // Choosing home again opens another tab with a fresh session; the first tab
            // keeps its state.
            drive_screen_until(&mut writer, &rx, &mut screen, b"\x1b[9;6u", in_repo);
            drive_screen_until(&mut writer, &rx, &mut screen, b"\x1b[116;6u\r", in_home);
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                b"printf 'home-fresh:%s\\n' \"${HOME_TAB_TOKEN-unset}\"\r",
                |contents| contents.contains("home-fresh:unset"),
            );
            drive_until(&mut writer, &rx, &mut screen, b"\x1b[113;6u", |contents| {
                contents.contains("Yes, delete worktree")
            });
            drive_screen_until(&mut writer, &rx, &mut screen, b"\x1b[H\r", |screen| {
                in_home(screen) && !screen.contents().contains("Yes, delete worktree")
            });
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                b"printf 'home-resumed:%s\\n' \"$HOME_TAB_TOKEN\"\r",
                |contents| contents.contains("home-resumed:kept"),
            );
            drive_screen_until(&mut writer, &rx, &mut screen, b"\x1b[9;6u", in_repo);

            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                b"FIRST_PANE_TOKEN=kept; printf 'first-%s\\n' prepared\r",
                |contents| contents.contains("first-prepared"),
            );
            let original_state = home.path().join("original-pane-state");
            let target_state = home.path().join("existing-checkout-state");
            let linked_status = git_output(&linked, &["status", "--porcelain"]);
            let trees_before_existing = git_output(&repo, &["worktree", "list", "--porcelain"]);
            let record_original = format!(
                "printf '%s\\n%s\\n%s\\n' \"$FIRST_PANE_TOKEN\" \"$(git branch --show-current)\" \"$(git rev-parse HEAD)\" > '{}'; printf 'reuse-%s\\n' original\r",
                original_state.display()
            );
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                record_original.as_bytes(),
                |contents| contents.contains("reuse-original"),
            );
            assert_eq!(
                std::fs::read_to_string(&original_state).unwrap(),
                format!("kept\nmain\n{original_head}\n"),
            );

            // Open a dormant checkout from the picker, then switch between its live tabs.
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                b"\x1b[112;6u\x1b[H\x1b[B\r",
                |contents| {
                    contents.contains("Open existing worktree")
                        && contents.contains("feature/other")
                },
            );
            drive_until(&mut writer, &rx, &mut screen, b"\x1b[F\r", agent_picker);
            drive_screen_until(&mut writer, &rx, &mut screen, b"\x1b[F\r", |screen| {
                selected_workspace(screen, "feature/other")
            });
            for (branch, marker, command) in [
                (
                    "feature/other",
                    "reuse-target",
                    format!(
                        "LINKED_TOKEN=retained; printf '%s\\n%s\\n%s\\n' \"$PWD\" \"$(git branch --show-current)\" \"$(git rev-parse HEAD)\" > '{}'; printf 'reuse-%s\\n' target\r",
                        target_state.display()
                    ),
                ),
                (
                    "main",
                    "original-session:kept",
                    "printf 'original-%s:%s\\n' session \"$FIRST_PANE_TOKEN\"\r".into(),
                ),
                (
                    "feature/other",
                    "linked-session:retained",
                    "printf 'linked-%s:%s\\n' session \"$LINKED_TOKEN\"\r".into(),
                ),
            ] {
                let title = if branch == "main" {
                    "project space"
                } else {
                    branch
                };
                let top = screen
                    .screen()
                    .rows(0, screen.screen().size().1)
                    .next()
                    .unwrap();
                let x = top.split_once(title).unwrap().0.chars().count() + 1;
                let click = format!("\x1b[<0;{x};1M\x1b[<0;{x};1m");
                drive_screen_until(&mut writer, &rx, &mut screen, click.as_bytes(), |screen| {
                    selected_workspace(screen, title)
                });
                drive_until(
                    &mut writer,
                    &rx,
                    &mut screen,
                    command.as_bytes(),
                    |contents| contents.contains(marker),
                );
            }
            assert_eq!(
                std::fs::read_to_string(&target_state).unwrap(),
                format!(
                    "{}\nfeature/other\n{original_head}\n",
                    linked.canonicalize().unwrap().display()
                ),
            );
            assert_eq!(
                git_output(&repo, &["worktree", "list", "--porcelain"]),
                trees_before_existing,
                "opening or focusing a registered checkout must not create another checkout",
            );
            assert_eq!(
                git_output(&linked, &["status", "--porcelain"]),
                linked_status
            );
            assert_eq!(
                std::fs::read_to_string(linked.join("tracked.txt")).unwrap(),
                "dirty linked contents\n",
            );
            assert_eq!(
                std::fs::read_to_string(linked.join("untracked.txt")).unwrap(),
                "untracked linked contents\n",
            );
            drive_until(&mut writer, &rx, &mut screen, b"\x1b[113;6u", |contents| {
                contents.contains("Yes, delete worktree")
            });
            drive_screen_until(&mut writer, &rx, &mut screen, b"\x1b[H\r", |screen| {
                let contents = screen.contents();
                in_repo(screen)
                    && !contents
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .contains("feature/other")
                    && !contents.contains("Yes, delete worktree")
            });
            assert!(
                linked.is_dir(),
                "closing the tab must retain the dirty checkout"
            );
            // Crit has no dialog that makes a worktree. One comes from the command an agent
            // runs when the user asks for it, and opens like any other folder.
            let new_tree = home.path().join("new-tree-path");
            let create = format!(
                "\"$CRIT_BIN\" worktree create integration-split > '{}' && printf 'tree-%s\\n' made\r",
                new_tree.display()
            );
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                create.as_bytes(),
                |contents| contents.contains("tree-made"),
            );
            let new_tree = std::fs::read_to_string(new_tree).unwrap();
            let open = format!("\x1b[116;6u\x1b[H\x1b[B\r{}\r\x1b[F\r", new_tree.trim_end());
            drive_screen_until(&mut writer, &rx, &mut screen, open.as_bytes(), |screen| {
                selected_workspace(screen, "integration-split")
                    && !screen
                        .contents()
                        .lines()
                        .skip(1)
                        .any(|line| line.contains("shell #"))
            });
            for index in 2..=10 {
                let previous = format!("previous-session-{index}");
                let command = format!("printf 'previous-session-%s\\n' {index}\r");
                drive_until(
                    &mut writer,
                    &rx,
                    &mut screen,
                    command.as_bytes(),
                    |contents| contents.contains(&previous),
                );
                drive_until(&mut writer, &rx, &mut screen, b"\x1b[112;6u", |contents| {
                    contents.contains("manual controls")
                });
                drive_until(
                    &mut writer,
                    &rx,
                    &mut screen,
                    b"\x1b[H\x1b[B\x1b[B\x1b[B\r",
                    agent_picker,
                );
                drive_until(&mut writer, &rx, &mut screen, b"\x1b[F\r", |contents| {
                    contents.contains("CRIT_TEST>")
                        && !contents.contains(&previous)
                        && !agent_picker(contents)
                });
            }
            pair.master
                .resize(PtySize {
                    rows: 9,
                    cols: 29,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            screen.screen_mut().set_size(9, 29);
            drive_until(&mut writer, &rx, &mut screen, b"", |contents| {
                contents.contains("enlarge")
            });
            writer.write_all(b"\x1b[21~y").unwrap();
            writer.flush().unwrap();
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "invisible confirmation terminated the application"
            );
            pair.master
                .resize(PtySize {
                    rows: 24,
                    cols: 100,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            screen.screen_mut().set_size(24, 100);
            drive_screen_until(&mut writer, &rx, &mut screen, b"", |screen| {
                selected_workspace(screen, "integration-split")
            });
            // Close-only and cancellation must never take the deletion path.
            let path_file = home.path().join("focused-checkout");
            let record_path = format!(
                "printf '%s' \"$PWD\" > '{}'; printf 'close-%s\\n' ready\r",
                path_file.display()
            );
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                record_path.as_bytes(),
                |contents| contents.contains("close-ready"),
            );
            let split = std::path::PathBuf::from(std::fs::read_to_string(path_file).unwrap());
            let close_menu = |contents: &str| contents.contains("Yes, delete worktree");
            drive_until(&mut writer, &rx, &mut screen, b"\x1b[113;6u", close_menu);
            drive_until(&mut writer, &rx, &mut screen, b"\r", |contents| {
                !close_menu(contents)
            });
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                b"printf 'cancel-%s\\n' retained\r",
                |contents| contents.contains("cancel-retained"),
            );

            // A refused deletion leaves both the tab and its data intact.
            let local_file = split.join("untracked.txt");
            std::fs::write(&local_file, "keep this work").unwrap();
            drive_until(&mut writer, &rx, &mut screen, b"\x1b[113;6u", close_menu);
            drive_until(&mut writer, &rx, &mut screen, b"\x1b[A\r", |contents| {
                contents.contains("refusing to remove dirty worktree")
            });
            assert_eq!(
                std::fs::read_to_string(&local_file).unwrap(),
                "keep this work"
            );
            drive_until(&mut writer, &rx, &mut screen, b"\x1b", |contents| {
                !contents.contains("refusing to remove dirty worktree")
            });
            drive_until(
                &mut writer,
                &rx,
                &mut screen,
                b"printf 'refused-%s\\n' alive\r",
                |contents| contents.contains("refused-alive"),
            );
            std::fs::remove_file(local_file).unwrap();

            // Close-only closes one instance, not every shell sharing this checkout.
            for remaining in (0..10).rev() {
                drive_until(&mut writer, &rx, &mut screen, b"\x1b[113;6u", close_menu);
                drive_until(&mut writer, &rx, &mut screen, b"\x1b[H\r", |contents| {
                    !close_menu(contents)
                });
                if remaining > 0 {
                    assert!(selected_workspace(screen.screen(), "integration-split"));
                }
            }
            assert!(
                !screen
                    .screen()
                    .contents()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .contains("integration-split")
            );
            assert!(split.is_dir(), "close-only deleted the checkout");

            // Reopen the retained checkout, then explicitly delete it.
            let reopen = format!("\x1b[116;6u\x1b[H\x1b[B\r{}\r\x1b[F\r", split.display());
            drive_screen_until(&mut writer, &rx, &mut screen, reopen.as_bytes(), |screen| {
                selected_workspace(screen, "integration-split")
            });
            drive_until(&mut writer, &rx, &mut screen, b"\x1b[113;6u", close_menu);
            drive_until(&mut writer, &rx, &mut screen, b"\x1b[A\r", |contents| {
                !close_menu(contents)
                    && !contents
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .contains("integration-split")
            });
            assert!(
                !split.exists(),
                "explicit deletion left the checkout on disk"
            );
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&repo)
                    .args([
                        "show-ref",
                        "--verify",
                        "--quiet",
                        "refs/heads/integration-split"
                    ])
                    .status()
                    .unwrap()
                    .success(),
                "checkout removal also deleted its branch"
            );
        }
        writer.write_all(b"\x1b[21~y").unwrap();
        writer.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline, "confirmation did not exit Crit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The file's contents once `ready`, for work that goes on beside an attached client.
#[track_caller]
fn file_until(path: &std::path::Path, ready: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let contents = std::fs::read_to_string(path).unwrap_or_default();
        if ready(&contents) {
            return contents;
        }
        assert!(Instant::now() < deadline, "{path:?} held {contents:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Crit on its own PTY with a throwaway `$HOME`. Only the `(name, script)` programs
/// given can act as agents or updaters; normal paths never inject update failures.
struct Crit {
    _child: ChildGuard,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    rx: mpsc::Receiver<Vec<u8>>,
    screen: vt100::Parser,
}

impl Crit {
    fn start(
        home: &std::path::Path,
        cwd: &std::path::Path,
        args: &[&str],
        programs: &[(&str, &str)],
    ) -> Self {
        Self::start_with_env(home, cwd, args, programs, &[])
    }

    fn start_with_env(
        home: &std::path::Path,
        cwd: &std::path::Path,
        args: &[&str],
        programs: &[(&str, &str)],
        env: &[(&str, &str)],
    ) -> Self {
        Self::start_at_size(home, cwd, args, programs, env, (24, 160))
    }

    fn start_at_size(
        home: &std::path::Path,
        cwd: &std::path::Path,
        args: &[&str],
        programs: &[(&str, &str)],
        env: &[(&str, &str)],
        (rows, cols): (u16, u16),
    ) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|directory| directory.join("git"))
            .find(|path| path.is_file())
            .unwrap()
            .canonicalize()
            .unwrap();
        if !bin.join("git").exists() {
            std::os::unix::fs::symlink(git, bin.join("git")).unwrap();
        }
        for (name, script) in programs {
            std::fs::write(bin.join(name), script).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_crit"));
        command.env("CRIT_NO_SELF_UPDATE", "1");
        if args.first() == Some(&"attach") {
            command.env_remove("CRIT_WINDOW_PID");
            command.env_remove("CRIT_SESSION");
        } else {
            command.arg("--no-kitty");
        }
        command.args(args);
        command.cwd(cwd);
        command.env("SHELL", "/bin/sh");
        command.env("TERM", "xterm-256color");
        command.env("TERM_PROGRAM", "crit-test-terminal");
        command.env("HOME", home);
        // Profile configuration and workspace state belong to the throwaway home.
        command.env_remove("CRIT_SESSION");
        command.env_remove("TMUX");
        command.env_remove("STY");
        command.env_remove("REX_SERVER");
        command.env_remove("REX_SESSION");
        command.env_remove("REX_BLOCK");
        command.env_remove("SSH_TTY");
        command.env_remove("SSH_CONNECTION");
        command.env_remove("CRIT_DESKTOP_FG");
        command.env_remove("CRIT_DESKTOP_BG");
        command.env_remove("XDG_CACHE_HOME");
        command.env_remove("XDG_CONFIG_HOME");
        command.env_remove("XDG_STATE_HOME");
        command.env_remove("XDG_DATA_HOME");
        command.env_remove("CODEX_HOME");
        command.env_remove("CODEX_SQLITE_HOME");
        command.env_remove("CLAUDE_CONFIG_DIR");
        command.env_remove("DISABLE_AUTOUPDATER");
        command.env_remove("DISABLE_UPDATES");
        command.env_remove("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC");
        command.env_remove("OPENCODE_DISABLE_AUTOUPDATE");
        command.env_remove("GEMINI_CLI_HOME");
        command.env("PATH", &bin);
        command.env("PS1", "CRIT_TEST> ");
        command.env("XDG_RUNTIME_DIR", home);
        // Scratch must land in the throwaway home, never in the user's sandbox.
        command.env("CRIT_SANDBOX", home.join("sandbox"));
        for &(key, value) in env {
            command.env(key, value);
        }
        let child = ChildGuard(pair.slave.spawn_command(command).unwrap());
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().unwrap();
        let writer = pair.master.take_writer().unwrap();
        let rx = pty::frames(reader);
        Self {
            _child: child,
            master: pair.master,
            writer,
            rx,
            screen: vt100::Parser::new(rows, cols, 0),
        }
    }

    #[track_caller]
    fn drive(&mut self, input: &[u8], ready: impl Fn(&str) -> bool) {
        drive_until(&mut self.writer, &self.rx, &mut self.screen, input, ready);
    }

    fn quit_saving_workspace(&mut self) {
        self.drive(b"\x1b[21~", |screen| screen.contains("Exit Crit?"));
        self.writer.write_all(b"y").unwrap();
        self.writer.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while self._child.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "Crit did not checkpoint on exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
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

    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(250);
        while let Ok(bytes) = self
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            self.screen.process(&bytes);
        }
    }

    fn click_text(&mut self, label: &str) {
        use unicode_width::UnicodeWidthStr;
        let screen = self.screen.screen();
        let (row, col) = screen
            .rows(0, screen.size().1)
            .enumerate()
            .find_map(|(row, text)| {
                let (left, _) = text.split_once(label)?;
                Some((row + 1, left.width() + 1))
            })
            .unwrap_or_else(|| panic!("missing click label {label:?}\n{}", screen.contents()));
        write!(self.writer, "\x1b[<0;{col};{row}M\x1b[<0;{col};{row}m").unwrap();
        self.writer.flush().unwrap();
    }
}

fn seed_snapshot(home: &std::path::Path, bytes: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    let directory = home.join(".local/state/crit");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = directory.join("workspace.json");
    std::fs::write(&file, bytes).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn shell_recovers_the_foreground_after_suspend_resume_and_interrupt() {
    let home = tempfile::tempdir().unwrap();
    let mut crit = Crit::start(
        home.path(),
        home.path(),
        &["--fresh", "--agent", "shell"],
        &[],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    crit.drive(
        b"/bin/stty -echo; set -m; /bin/sh -c 'printf \"job-%s\\n\" ready; read value; printf \"resumed:%s\\n\" \"$value\"; exec /bin/sleep 30'\r",
        |screen| screen.contains("job-ready"),
    );
    crit.drive(b"\x1a", |screen| {
        screen.contains("Stopped") || screen.contains("Suspended")
    });
    crit.drive(b"fg\rfrom-foreground\r", |screen| {
        screen.contains("resumed:from-foreground")
    });
    crit.drive(b"\x03printf 'shell-still:%s\\n' live\r", |screen| {
        screen.contains("shell-still:live")
    });
}

#[test]
fn attach_detach_keeps_the_live_shell_and_its_environment() {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    use std::process::{Command, Stdio};
    let Some(tmux) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|folder| folder.join("tmux"))
        .find(|path| path.is_file())
    else {
        eprintln!("skipped: tmux is not installed");
        return;
    };
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let home = directory.path();
    let bin = home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(tmux.canonicalize().unwrap(), bin.join("tmux")).unwrap();
    let hash = format!(
        "{:x}",
        Sha256::digest(
            home.canonicalize()
                .unwrap()
                .join(".local/state/crit")
                .as_os_str()
                .as_bytes()
        )
    );
    let label = format!("crit-{}", &hash[..20]);
    struct Server(Command);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.status();
        }
    }
    let tmux_command = || {
        let mut cmd = Command::new(&tmux);
        cmd.env("TMUX_TMPDIR", home).args(["-L", &label]);
        cmd
    };
    let mut cleanup = tmux_command();
    cleanup
        .arg("kill-server")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _server = Server(cleanup);
    let tmux_output = |args: &[&str]| {
        let output = tmux_command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let display = |format| tmux_output(&["display-message", "-p", "-t", "=crit:", format]);
    let wait_geometry = |expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let actual = display("#{session_attached} #{pane_width}x#{pane_height}");
            if actual == expected {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "expected {expected}, got {actual}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let theme = home.join(".config/kitty/kitty.conf");
    std::fs::create_dir_all(theme.parent().unwrap()).unwrap();
    std::fs::write(&theme, "foreground #ffffff\nbackground #000000\n").unwrap();
    let env = [
        ("TMUX_TMPDIR", home.to_str().unwrap()),
        ("KITTY_WINDOW_ID", "1"),
    ];
    let title = home.file_name().unwrap().to_str().unwrap();
    let mut first = Crit::start_with_env(
        home,
        home,
        &[
            "--fresh",
            "--repo",
            home.to_str().unwrap(),
            "--agent",
            "shell",
        ],
        &[],
        &env,
    );
    first.drive(b"", |screen| screen.contains(title));
    // Leave a foreground job waiting for input beyond both edges of the smaller terminal.
    let job = concat!(
        "export CRIT_ATTACH_TEST=LIVE-SHELL; ",
        "/bin/sh -c 'printf \"\\033[999;120Hpan-%s\" ready; while read -r reply; do ",
        "printf \"\\n%s-%s\\n\" \"$reply\" \"$CRIT_ATTACH_TEST\"; done'\r",
    );
    first.drive(job.as_bytes(), |screen| {
        screen
            .lines()
            .skip(16)
            .any(|line| line.find("pan-ready").is_some_and(|col| col >= 90))
    });
    assert_eq!(display("#{window-size}"), "largest");
    // Older workspaces inherit tmux's activity-based sizing and may have a local override.
    tmux_output(&["set-option", "-gw", "window-size", "latest"]);
    tmux_output(&["set-option", "-w", "-t", "=crit:", "window-size", "latest"]);
    // A terminal opened by a Crit shell can inherit the original pane's markers.
    let original_session = unsafe { libc::getsid(0) }.to_string();
    let mut inherited = env.to_vec();
    inherited.extend([
        ("CRIT_WINDOW_PID", "123"),
        ("CRIT_SESSION", "1"),
        ("CRIT_PANE_PID", original_session.as_str()),
    ]);
    let mut smaller = Crit::start_at_size(home, home, &["attach"], &[], &inherited, (16, 90));
    smaller.drive(b"", |screen| screen.contains("pan-ready"));
    smaller.drive(b"SMALL\r", |screen| screen.contains("SMALL-LIVE-SHELL"));
    first.drive(b"", |screen| screen.contains("SMALL-LIVE-SHELL"));
    wait_geometry("2 160x24");
    // Width and height may come from different clients. Both retain input to the same job.
    smaller.resize(30, 90);
    wait_geometry("2 160x30");
    smaller.drive(b"TALL\r", |screen| screen.contains("TALL-LIVE-SHELL"));
    smaller.resize(16, 172);
    wait_geometry("2 172x24");
    first.drive(b"WIDE\r", |screen| screen.contains("WIDE-LIVE-SHELL"));
    smaller.resize(16, 90);
    wait_geometry("2 160x24");
    // Ctrl+B is an agent's key, not tmux's.
    assert_ne!(tmux_output(&["show-options", "-gv", "prefix"]), "C-b");
    drop(first);
    smaller.drive(b"ALONE\r", |screen| screen.contains("ALONE-LIVE-SHELL"));
    wait_geometry("1 90x16");
    let state_alias = home.join("state-alias");
    std::os::unix::fs::symlink(home.join(".local/state"), &state_alias).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_crit"))
        .env("CRIT_NO_SELF_UPDATE", "1")
        .arg("detach")
        .env("HOME", home)
        .env("XDG_STATE_HOME", state_alias)
        .env("PATH", bin)
        .envs(env)
        .status()
        .unwrap();
    assert!(status.success());
    drop(smaller);
    let mut second = Crit::start_with_env(home, home, &["resume"], &[], &env);
    second.drive(b"", |screen| screen.contains(title));
    second.drive(b"AGAIN\r", |screen| screen.contains("AGAIN-LIVE-SHELL"));
    wait_geometry("1 160x24");
    // Crit hears that its window closed and another opened, so it picks up a theme that changed
    // in between.
    let tab = |screen: &vt100::Screen| {
        (0..screen.size().1)
            .map(|x| screen.cell(0, x).unwrap().bgcolor())
            .find(|color| *color != vt100::Color::Default)
    };
    let black = tab(second.screen.screen());
    assert!(black.is_some());
    // A closed window takes its client with it, and tmux reports no focus change for that.
    let client: i32 = tmux_output(&["list-clients", "-F", "#{client_pid}"])
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(client, libc::SIGKILL) }, 0);
    wait_geometry("0 160x24");
    drop(second);
    std::fs::write(&theme, "foreground #ffffff\nbackground #400000\n").unwrap();
    let mut second = Crit::start_with_env(home, home, &["resume"], &[], &env);
    drive_screen_until(
        &mut second.writer,
        &second.rx,
        &mut second.screen,
        b"",
        |screen| tab(screen).is_some_and(|color| Some(color) != black),
    );
    // F10 can give the shell back and leave everything running, other windows included.
    let mut other = Crit::start_with_env(home, home, &["attach"], &[], &env);
    other.drive(b"", |screen| screen.contains(title));
    other.drive(b"OTHER\r", |screen| screen.contains("OTHER-LIVE-SHELL"));
    wait_geometry("2 160x24");
    second.drive(b"\x1b[21~", |screen| screen.contains("Leave it running"));
    second.drive(b"d", |screen| screen.contains("Crit is still running"));
    wait_geometry("1 160x24");
    other.drive(b"STAYS\r", |screen| screen.contains("STAYS-LIVE-SHELL"));
    other.drive(b"\x1b[21~", |screen| screen.contains("Leave it running"));
    other.drive(b"d", |screen| screen.contains("Crit is still running"));
    wait_geometry("0 160x24");
    // A program's tmux that goes with its window, like Workbox's, does not stand in for Crit's
    // own. Someone's own server does.
    let inside = home.join("inside");
    std::fs::write(
        &inside,
        format!(
            "#!/bin/sh\nexec {} --no-kitty\n",
            env!("CARGO_BIN_EXE_crit")
        ),
    )
    .unwrap();
    let private = home.join("window");
    for server in [["-S", private.to_str().unwrap()], ["-L", "outer"]] {
        let mut outer = Command::new(&tmux);
        outer
            .env("TMUX_TMPDIR", home)
            .args(server)
            .args(["-f", "/dev/null", "kill-server"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let outer = Server(outer);
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 160,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut window = CommandBuilder::new(&tmux);
        window.args(server);
        window.args([
            "-f",
            "/dev/null",
            "start-server",
            ";",
            "set",
            "-g",
            "status",
            "off",
            ";",
        ]);
        window.args(["new-session", "/bin/sh", inside.to_str().unwrap()]);
        window.cwd(home);
        window.env_clear();
        for (key, value) in [
            ("HOME", home.to_str().unwrap()),
            ("PATH", home.join("bin").to_str().unwrap()),
            ("SHELL", "/bin/sh"),
            ("TERM", "xterm-256color"),
            ("LANG", "C.UTF-8"),
            ("TMUX_TMPDIR", home.to_str().unwrap()),
            ("XDG_RUNTIME_DIR", home.to_str().unwrap()),
            ("CRIT_SANDBOX", home.join("sandbox").to_str().unwrap()),
            ("CRIT_NO_SELF_UPDATE", "1"),
        ] {
            window.env(key, value);
        }
        let child = ChildGuard(pair.slave.spawn_command(window).unwrap());
        drop(pair.slave);
        let rx = pty::frames(pair.master.try_clone_reader().unwrap());
        let mut writer = pair.master.take_writer().unwrap();
        let mut screen = vt100::Parser::new(24, 160, 0);
        if server[0] == "-S" {
            drive_until(&mut writer, &rx, &mut screen, b"", |screen| {
                screen.contains(title)
            });
            drive_until(&mut writer, &rx, &mut screen, b"NESTED\r", |screen| {
                screen.contains("NESTED-LIVE-SHELL")
            });
            wait_geometry("1 160x24");
        } else {
            // The workspace is live elsewhere, so this window opens on its own beside it.
            drive_until(&mut writer, &rx, &mut screen, b"", |screen| {
                screen.contains("Unsaved")
            });
        }
        drop(outer);
        drop(child);
        wait_geometry("0 160x24");
    }
}

#[cfg(target_os = "macos")]
fn rgb_at_text(screen: &vt100::Screen, needle: &str) -> Option<vt100::Color> {
    use unicode_width::UnicodeWidthStr;
    screen
        .rows(0, screen.size().1)
        .enumerate()
        .find_map(|(row, text)| {
            let (left, _) = text.split_once(needle)?;
            screen
                .cell(row as u16, left.width() as u16)
                .map(vt100::Cell::fgcolor)
        })
}

#[cfg(target_os = "macos")]
#[test]
fn ghostty_surface_colors_follow_focus_and_never_become_pane_input() {
    let home = tempfile::tempdir().unwrap();
    // --no-kitty in the fixture keeps Automation off. Supply actual terminal
    // replies through the outer PTY to exercise crossterm and the frame writer.
    let mut crit = Crit::start_with_env(
        home.path(),
        home.path(),
        &["--fresh", "--agent", "shell"],
        &[],
        &[
            ("TERM", "xterm-ghostty"),
            ("TERM_PROGRAM", "ghostty"),
            ("NO_COLOR", ""),
        ],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    crit.writer.write_all(b"/bin/stty raw -echo; printf '\\033[38;2;144;191;255mchild-%s\\033[0m\\n' color; (while [ ! -e query ]; do /bin/sleep 0.02; done; printf '\\033]10;?\\007\\033]11;?\\007' > /dev/tty) & exec /bin/cat > typed\r").unwrap();
    let typed = home.path().join("typed");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !typed.is_file() {
        assert!(Instant::now() < deadline, "shell did not start recording");
        std::thread::sleep(Duration::from_millis(5));
    }
    // First type while no color answer exists, then split a reply across a
    // delay markedly longer than the normal Option+] disambiguation.
    crit.writer.write_all(b"a\x1b]10;rgb:1010/").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    for (index, (keys, tint)) in [
        (
            b"2020/3030\x07b\x1b]11;rgb:f0f0/e0e0/d0d0\x1b\\c".as_slice(),
            vt100::Color::Rgb(212, 200, 188),
        ),
        (
            b"\x1b[O\x1b[I\x1b]11;rgb:10/20/30\x1b\\d\x1b]10;rgb:f0/e0/d0\x07e",
            vt100::Color::Rgb(44, 56, 68),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        drive_screen_until(
            &mut crit.writer,
            &crit.rx,
            &mut crit.screen,
            keys,
            |screen| {
                (0..screen.size().1).any(|x| {
                    screen
                        .cell(0, x)
                        .is_some_and(|c| c.contents() == "▎" && c.bgcolor() == tint)
                })
            },
        );
        if index == 0 {
            assert_eq!(
                rgb_at_text(crit.screen.screen(), "child-color"),
                Some(vt100::Color::Rgb(144, 191, 255))
            );
            crit.drive(b"\x1b[102;6u", |screen| screen.contains("Esc close"));
            assert_eq!(
                rgb_at_text(crit.screen.screen(), "Find "),
                Some(vt100::Color::Rgb(27, 70, 132))
            );
            crit.drive(b"\x1b", |screen| !screen.contains("Esc close"));
            crit.drive(b"\x1bOQ", |screen| screen.contains("Offload jobs"));
            crit.drive(b"\x1bOQ", |screen| !screen.contains("Offload jobs"));
        }
    }
    // Genuine Option+] followed by ordinary typing and a completed bracketed
    // paste must survive tentative report parsing byte-for-byte.
    crit.drive(b"\x1b[24~", |screen| screen.contains("Pane keys"));
    crit.writer
        .write_all(b"\x1b]1z\x1b[A\x1b[200~ done\x1b[201~")
        .unwrap();
    let await_record = |expected: &[u8]| {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let bytes = std::fs::read(&typed).unwrap();
            if bytes == expected || Instant::now() >= deadline {
                assert_eq!(bytes, expected);
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let mut expected = b"abcde\x1b]1z\x1b[A done".to_vec();
    await_record(&expected);
    // No subsequent key or terminal response is available to wake a partial match.
    let partial = b"\x1b]10;rgb:123/";
    crit.writer.write_all(partial).unwrap();
    expected.extend_from_slice(partial);
    await_record(&expected);
    // A pane asking for its default colors must get the latest outer pair.
    std::fs::write(home.path().join("query"), []).unwrap();
    expected.extend_from_slice(b"\x1b]10;rgb:f0f0/e0e0/d0d0\x1b\\\x1b]11;rgb:1010/2020/3030\x1b\\");
    await_record(&expected);
}

#[cfg(target_os = "macos")]
#[test]
fn ghostty_queries_only_the_direct_terminal() {
    let original_pane = unsafe { libc::getsid(0) }.to_string();
    for (environment, direct) in [
        (
            vec![("TERM", "xterm-ghostty"), ("TERM_PROGRAM", "ghostty")],
            true,
        ),
        (
            vec![
                ("TERM", "xterm-ghostty"),
                ("TERM_PROGRAM", "ghostty"),
                ("CRIT_WINDOW_PID", "123"),
                ("CRIT_SESSION", "1"),
                ("CRIT_PANE_PID", original_pane.as_str()),
            ],
            true,
        ),
        (
            vec![
                ("TERM", "tmux-256color"),
                ("TERM_PROGRAM", "ghostty"),
                ("TMUX", "/tmp/crit-test-tmux,42,0"),
            ],
            false,
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let mut crit = Crit::start_with_env(
            home.path(),
            home.path(),
            &["--fresh", "--agent", "shell"],
            &[],
            &environment,
        );
        let mut output = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !crit.screen.screen().contents().contains("CRIT_TEST>") {
            let bytes = crit
                .rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            output.extend_from_slice(&bytes);
            crit.screen.process(&bytes);
        }
        for query in [b"\x1b]10;?", b"\x1b]11;?"] {
            assert_eq!(
                output.windows(query.len()).any(|window| window == query),
                direct
            );
        }
        crit.drive(
            b"\x1b[200~printf 'paste-%s\\n' works\x1b[201~\r",
            |screen| screen.lines().any(|line| line.trim() == "paste-works"),
        );
    }
}

#[test]
fn startup_project_chooser_opens_the_clicked_terminal() {
    use unicode_width::UnicodeWidthStr;
    let home = tempfile::tempdir().unwrap();
    let mut crit = Crit::start(home.path(), home.path(), &["--fresh"], &[]);
    crit.drive(b"", |screen| screen.contains("New terminal"));
    let (row, col) = crit
        .screen
        .screen()
        .rows(0, 160)
        .enumerate()
        .find_map(|(row, text)| {
            let (left, _) = text.split_once("New terminal")?;
            left.contains('▎').then_some((row + 1, left.width() + 1))
        })
        .expect("selected terminal row");
    let pointer = format!("\x1b[<0;{col};{row}m\x1b[<0;{col};{row}M\x1b[<0;{col};{row}m");
    crit.drive(pointer.as_bytes(), |screen| screen.contains("CRIT_TEST>"));
}

#[test]
fn hosted_picker_signs_in_per_profile_clones_and_reuses_a_renamed_checkout() {
    use std::fs;
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let upstream = root.join("upstream");
    fs::create_dir(&upstream).unwrap();
    git_output(&upstream, &["init", "-q", "-b", "main"]);
    let commit = |value| {
        fs::write(upstream.join("file"), value).unwrap();
        git_output(&upstream, &["add", "file"]);
        git_output(
            &upstream,
            &[
                "-c",
                "user.name=Alice",
                "-c",
                "user.email=alice@example.invalid",
                "commit",
                "-qm",
                value,
            ],
        );
    };
    commit("one");
    let projects = root.join("projects");
    let unrelated = projects.join("app");
    fs::create_dir_all(&unrelated).unwrap();
    fs::write(unrelated.join("keep"), "local").unwrap();
    let settings = root.join(".config/crit");
    fs::create_dir_all(&settings).unwrap();
    fs::write(
        settings.join("settings.json"),
        r#"{"enabled":[],"projects_dir":"projects"}"#,
    )
    .unwrap();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("git"))
        .find(|p| p.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    // Keep Crit::start from symlinking the real git over the test fixture.
    fs::write(bin.join("git"), "").unwrap();
    let cli = include_str!("fixtures/hosted-cli.sh");
    let mut crit = Crit::start_with_env(
        root,
        root,
        &["--fresh"],
        &[
            ("gh", cli),
            ("glab", cli),
            ("git", include_str!("fixtures/hosted-git.sh")),
        ],
        &[
            ("TEST_GIT", git.to_str().unwrap()),
            ("TEST_UPSTREAM", upstream.to_str().unwrap()),
            ("GH_TOKEN", "wrong"),
            ("GITLAB_TOKEN", "wrong"),
            ("CI_JOB_TOKEN", "wrong"),
        ],
    );
    crit.drive(b"", |s| s.contains("New terminal"));
    assert!(!settings.join("github").exists());
    crit.click_text("GitLab");
    crit.drive(b"", |s| s.contains("company hostname"));
    crit.drive(b"company.invalid\r", |s| {
        s.contains("A123BCDE") && s.contains("company.invalid/oauth/device")
    });
    crit.drive(b"", |s| s.contains("company/team/app"));
    crit.click_text("GitHub");
    crit.drive(b"", |s| s.contains("Enter to sign in to GitHub"));
    fs::write(root.join("slow-list"), "").unwrap();
    crit.drive(b"\r", |s| s.contains("ABCD-EFGH"));
    crit.drive(b"", |s| {
        s.contains("Loading repositories…  1s") && !s.contains("ABCD-EFGH")
    });
    fs::remove_file(root.join("slow-list")).unwrap();
    crit.drive(b"", |s| {
        s.contains("org/first") && s.contains("alice/app") && s.contains("other/app")
    });
    crit.drive(b"alice/app\r", |s| {
        s.contains("Clone alice/app") && s.contains("Use ~/projects")
    });
    assert!(!projects.join("alice--app").exists());
    fs::write(root.join("slow-clone"), "").unwrap();
    crit.drive(b"\r", |s| s.contains("Cloning repository"));
    crit.drive(b"", |s| s.contains("CRIT_TEST>"));
    fs::remove_file(root.join("slow-clone")).unwrap();
    assert_eq!(fs::read_to_string(unrelated.join("keep")).unwrap(), "local");
    let cloned = projects.join("alice--app");
    assert_eq!(fs::read_to_string(cloned.join("file")).unwrap(), "one");
    assert_eq!(
        git_output(&cloned, &["remote", "get-url", "origin"]),
        "https://github.com/alice/app.git"
    );
    drop(crit);

    let renamed = projects.join("renamed");
    fs::rename(&cloned, &renamed).unwrap();
    git_output(
        &renamed,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:Alice/App.git",
        ],
    );
    commit("two");
    let mut crit = Crit::start_with_env(
        root,
        root,
        &["--fresh"],
        &[],
        &[
            ("TEST_GIT", git.to_str().unwrap()),
            ("TEST_UPSTREAM", upstream.to_str().unwrap()),
        ],
    );
    crit.drive(b"", |s| s.contains("renamed"));
    crit.drive(b"\r", |s| s.contains("CRIT_TEST>"));
    crit.drive(b"\x1b[116;6u", new_tab_launcher);
    crit.click_text("GitHub");
    crit.drive(b"", |s| s.contains("alice/app"));
    fs::write(root.join("slow-fetch"), "").unwrap();
    crit.click_text("alice/app");
    crit.drive(b"", |s| {
        s.contains("Fetching updates") && s.contains("Esc cancel")
    });
    crit.drive(b"\x1b", new_tab_launcher);
    fs::remove_file(root.join("slow-fetch")).unwrap();
    assert_eq!(fs::read_to_string(renamed.join("file")).unwrap(), "one");
    crit.drive(b"\t", |s| s.contains("alice/app"));
    // One successful list per process, even after cancelling and trying again.
    assert_eq!(
        fs::read_to_string(root.join("github-lists")).unwrap(),
        "list\nlist\n"
    );
    crit.click_text("alice/app");
    crit.drive(b"", |s| !s.contains("New tab") && s.contains("CRIT_TEST>"));
    assert_eq!(fs::read_to_string(renamed.join("file")).unwrap(), "two");
    assert!(!cloned.exists());
    // New tab on the current hosted checkout must leave the live session intact
    // and select a new one, even when the default program hasn't changed.
    crit.drive(b"PREVIOUS=old; printf 'previous-%s\\n' ready\r", |s| {
        s.contains("previous-ready")
    });
    fs::write(renamed.join("file"), "local edit").unwrap();
    commit("three");
    crit.drive(b"\x1b[116;6u", new_tab_launcher);
    crit.drive(b"\t", |s| s.contains("alice/app"));
    crit.click_text("alice/app");
    crit.drive(b"", |s| !s.contains("New tab") && s.contains("CRIT_TEST>"));
    crit.drive(b"printf 'selected-%s\\n' \"${PREVIOUS:-new}\"\r", |s| {
        s.contains("selected-new") || s.contains("selected-old")
    });
    assert!(crit.screen.screen().contents().contains("selected-new"));
    assert_eq!(
        fs::read_to_string(renamed.join("file")).unwrap(),
        "local edit"
    );

    // Signing out externally invalidates a warm list immediately.
    let account = settings.join("github/account.json");
    let saved = fs::read(&account).unwrap();
    fs::remove_file(&account).unwrap();
    crit.drive(b"\x1b[116;6u", new_tab_launcher);
    crit.drive(b"\t", |s| s.contains("Enter to sign in to GitHub"));
    fs::write(account, saved).unwrap();
    crit.drive(b"\x1b", new_tab_launcher);

    // Browse to a different parent and make it this profile's default.
    let preferred = projects.join("preferred");
    fs::create_dir_all(&preferred).unwrap();
    crit.click_text("GitLab");
    crit.drive(b"", |s| s.contains("company/team/app"));
    crit.drive(b"\r", |s| s.contains("preferred/"));
    crit.drive(b"\x1b", |s| {
        s.contains("company/team/app") && !s.contains("Clone ")
    });
    assert!(!preferred.join("app").exists());
    crit.drive(b"\r", |s| s.contains("preferred/"));
    crit.click_text("preferred/");
    crit.drive(b"", |s| s.contains("Use ~/projects/preferred"));
    crit.click_text("Set as default and clone");
    crit.drive(b"", |s| !s.contains("New tab") && s.contains("CRIT_TEST>"));
    assert_eq!(
        fs::read_to_string(preferred.join("app/file")).unwrap(),
        "three"
    );
    let profile = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(settings.join("settings.json")).unwrap()).unwrap()
    };
    assert_eq!(profile()["enabled"], serde_json::json!([]));
    assert_eq!(
        profile()["projects_dir"],
        serde_json::json!(preferred.canonicalize().unwrap())
    );

    // A one-time location can be outside that tree. Opening it again finds the
    // actual clone without changing the default or making a second copy.
    let once = root.join("one time/first");
    crit.drive(b"\x1b[116;6u", new_tab_launcher);
    crit.drive(b"\t", |s| s.contains("org/first"));
    crit.drive(b"\r", |s| {
        s.contains("Clone org/first") && s.contains("preferred")
    });
    crit.drive(b"~/one time", |s| s.contains("Use ~/one time"));
    crit.drive(b"\r", |s| {
        !s.contains("New tab") && s.contains("CRIT_TEST>")
    });
    assert_eq!(fs::read_to_string(once.join("file")).unwrap(), "three");
    assert_eq!(
        profile()["projects_dir"],
        serde_json::json!(preferred.canonicalize().unwrap())
    );
    commit("four");
    crit.drive(b"\x1b[116;6u", new_tab_launcher);
    crit.drive(b"\t", |s| s.contains("org/first"));
    crit.drive(b"\r", |s| {
        !s.contains("New tab") && s.contains("CRIT_TEST>")
    });
    assert_eq!(fs::read_to_string(once.join("file")).unwrap(), "four");
    assert!(!preferred.join("first").exists());
}

#[test]
fn profile_projects_dir_scopes_startup_and_new_tab_pickers() {
    let home = tempfile::tempdir().unwrap();
    let projects = home.path().join("my projects");
    let launch = home.path().join("elsewhere");
    for repo in [
        projects.join("included-repo"),
        launch.join("unrelated-repo"),
    ] {
        std::fs::create_dir_all(&repo).unwrap();
        git_output(&repo, &["init", "-q"]);
    }
    let folder_setting = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_crit"))
            .env("CRIT_NO_SELF_UPDATE", "1")
            .current_dir(&launch)
            .env("HOME", home.path())
            .env_remove("XDG_CONFIG_HOME")
            .args(["settings", "projects-dir"])
            .args(args)
            .output()
            .unwrap()
    };
    let set = folder_setting(&["~/my projects"]);
    assert!(set.status.success());
    let expected = format!("{}\n", projects.display());
    assert_eq!(set.stdout, expected.as_bytes());
    assert_eq!(folder_setting(&[]).stdout, expected.as_bytes());
    let mut crit = Crit::start(home.path(), &launch, &["--fresh"], &[]);
    crit.drive(b"", |s| s.contains("included-repo"));
    assert!(!crit.screen.screen().contents().contains("unrelated-repo"));
    crit.drive(b"\r", |s| s.contains("CRIT_TEST>"));
    crit.drive(b"\x1b[116;6u", new_tab_launcher);
    crit.drive(b"\x1b[B\r", |s| s.contains("included-repo"));
    assert!(!crit.screen.screen().contents().contains("unrelated-repo"));
    let reset = folder_setting(&["--reset"]);
    assert!(reset.status.success());
    let default = if cfg!(target_os = "macos") {
        "code"
    } else {
        "development"
    };
    assert_eq!(
        reset.stdout,
        format!("{}\n", home.path().join(default).display()).as_bytes()
    );
}

#[test]
fn trackpad_operates_the_command_split_and_settings_pickers() {
    let home = tempfile::tempdir().unwrap();
    let mut crit = Crit::start(
        home.path(),
        home.path(),
        &["--fresh", "--agent", "shell"],
        &[],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    crit.drive(b"\x1b[112;6usplit", |screen| {
        screen.contains("Split side by side")
    });
    crit.click_text("Split side by side");
    crit.drive(b"", |screen| screen.contains("shell #"));
    crit.drive(b"", |screen| screen.matches("CRIT_TEST>").count() == 2);
    crit.drive(b"\x1b[112;6usetting", |screen| {
        screen.contains("Agent settings (/setting)")
    });
    crit.click_text("Agent settings (/setting)");
    crit.drive(b"", |screen| screen.contains("Crit settings · agents"));
    crit.click_text("[ ] Codex");
    crit.drive(b"", |screen| screen.contains("[x] Codex"));
    crit.click_text("Esc cancel");
    crit.drive(b"", |screen| !screen.contains("Crit settings · agents"));
    let settings = home.path().join(".config/crit/settings.json");
    assert!(!settings.exists());
    drop(crit);

    let mut editor = Crit::start(home.path(), home.path(), &["settings"], &[]);
    editor.drive(b"", |screen| screen.contains("[ ] Codex"));
    editor.click_text("[ ] Codex");
    editor.drive(b"", |screen| screen.contains("[x] Codex"));
    editor.click_text("Enter save");
    let deadline = Instant::now() + Duration::from_secs(3);
    while editor._child.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "Save did not close settings");
        std::thread::sleep(Duration::from_millis(10));
    }
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(settings).unwrap()).unwrap();
    assert!(
        saved["enabled"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent == "codex")
    );
}

#[test]
fn sidebar_lists_every_checkout_forgets_dead_ones_and_warns_before_discarding_work() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let commit = [
        "-c",
        "user.name=Crit Test",
        "-c",
        "user.email=crit@example.invalid",
        "commit",
        "-q",
        "-m",
        "initial",
    ];
    git_output(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("tracked"), "first\n").unwrap();
    git_output(&repo, &["add", "tracked"]);
    git_output(&repo, &commit);
    // One checkout with uncommitted work, and three whose directory was deleted outside Git:
    // two on a branch, and one that holds a commit no branch has.
    let spare = home.path().join("spare");
    let dead = home.path().join("dead");
    let later = home.path().join("later");
    let gone = home.path().join("gone");
    for (branch, path) in [
        ("spare", &spare),
        ("dead", &dead),
        ("later", &later),
        ("gone", &gone),
    ] {
        let path = path.to_str().unwrap();
        git_output(&repo, &["worktree", "add", "-q", "-b", branch, path]);
    }
    std::fs::write(spare.join("tracked"), "edited\n").unwrap();
    std::fs::write(spare.join("notes"), "untracked\n").unwrap();
    git_output(&gone, &["checkout", "-q", "--detach"]);
    std::fs::write(gone.join("tracked"), "second\n").unwrap();
    git_output(&gone, &["add", "tracked"]);
    git_output(&gone, &commit);
    std::fs::remove_dir_all(&dead).unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let checkouts = || git_output(&repo, &["worktree", "list", "--porcelain"]);
    assert_eq!(checkouts().matches("worktree ").count(), 5);

    let mut crit = Crit::start(home.path(), &repo, &["--fresh", "--agent", "shell"], &[]);
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    // Ctrl+Shift+B: no checkout has a tab, and each is listed under the project, except the
    // dead one. Crit forgot it by itself: nothing was lost with it.
    crit.drive(b"\x1b[98;6u", |screen| {
        screen.contains("by project")
            && screen.contains("spare")
            && screen.contains("later")
            && screen.contains("gone  missing")
            && !screen.contains("dead")
    });
    assert_eq!(crit.screen.screen().contents().matches('🗑').count(), 3);
    assert_eq!(checkouts().matches("worktree ").count(), 4);
    // One that dies while Crit runs goes the same way.
    std::fs::remove_dir_all(&later).unwrap();
    crit.drive(b"", |screen| !screen.contains("later"));
    assert_eq!(checkouts().matches("worktree ").count(), 3);
    // A press is ignored until the sidebar has slid into place.
    crit.settle();
    let trash = |crit: &mut Crit, checkout: &str| {
        use unicode_width::UnicodeWidthStr;
        let screen = crit.screen.screen();
        let (row, col) = screen
            .rows(0, screen.size().1)
            .enumerate()
            .find_map(|(row, text)| {
                let (left, _) = text.split_once('🗑')?;
                left.contains(checkout).then(|| (row + 1, left.width() + 1))
            })
            .unwrap_or_else(|| panic!("no 🗑 beside {checkout:?}\n{}", screen.contents()));
        write!(crit.writer, "\x1b[<0;{col};{row}M\x1b[<0;{col};{row}m").unwrap();
        crit.writer.flush().unwrap();
    };

    trash(&mut crit, "spare");
    crit.drive(b"", |screen| {
        screen.contains("Deletes 2 uncommitted files") && screen.contains("y delete anyway")
    });
    assert!(spare.join("notes").exists(), "asking deletes nothing");
    crit.drive(b"y", |screen| {
        !screen.contains("Confirm removal") && !screen.contains("spare")
    });
    assert!(!spare.exists());
    assert_eq!(checkouts().matches("worktree ").count(), 2);

    // The commit that only the missing checkout holds keeps it listed until the user says so.
    trash(&mut crit, "gone");
    crit.drive(b"", |screen| {
        screen.contains("Remove Git registration?")
            && screen.contains("Drops 1 commit that no branch holds")
            && screen.contains("y delete anyway")
    });
    assert_eq!(checkouts().matches("worktree ").count(), 2);
    crit.drive(b"y", |screen| {
        !screen.contains("Confirm removal") && !screen.contains("gone")
    });
    assert_eq!(checkouts().matches("worktree ").count(), 1);
    // A checkout and its branch have independent lifetimes.
    let branches = git_output(&repo, &["branch", "--format=%(refname:short)"]);
    assert_eq!(branches, "dead\ngone\nlater\nmain\nspare");
    assert_eq!(
        std::fs::read_to_string(repo.join("tracked")).unwrap(),
        "first\n"
    );
}

#[test]
fn selected_tab_emphasizes_the_complete_session_label() {
    use unicode_width::UnicodeWidthStr;

    for no_color in ["", "1"] {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let project = home.join("crit界");
        std::fs::create_dir(&project).unwrap();
        let config = home.join(".config/crit");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("settings.json"),
            r#"{"enabled":["omp","codex"]}"#,
        )
        .unwrap();
        seed_snapshot(
            home,
            &serde_json::to_vec(&serde_json::json!({
                "version": 1, "active_project": 0, "native_keys": false, "agent_cpu_limited": false,
                "projects": [{
                    "terminal_only": true, "active": 0, "secondary": null,
                    "focus_secondary": false, "layout": "full",
                    "workspaces": [{
                        "path": project, "selected": 0,
                        "sessions": [{"kind": "omp", "label": "界 omp"}, {"kind": "codex"}]
                    }]
                }]
            }))
            .unwrap(),
        );
        let agent = r#"#!/bin/sh
case "$1" in
    --version) echo "codex-cli 0.0.0-test"; exit 0;;
    config) echo '{"value":true}'; exit 0;;
    update) exit 0;;
    usage) echo "[]"; exit 0;;
    features) exit 0;;
esac
echo "pane ready"
exec /bin/sleep 30
"#;
        let mut crit = Crit::start_with_env(
            home,
            home,
            &[],
            &[("omp", agent), ("codex", agent)],
            &[
                ("NO_COLOR", no_color),
                ("CRIT_DESKTOP_FG", "#e9e0e4"),
                ("CRIT_DESKTOP_BG", "#281e27"),
            ],
        );
        crit.drive(b"", |screen| screen.contains("pane ready"));
        for (input, active) in [(b"".as_slice(), "界 omp"), (b"\x1b[9;5u", "codex")] {
            drive_screen_until(
                &mut crit.writer,
                &crit.rx,
                &mut crit.screen,
                input,
                |screen| selected_workspace(screen, active),
            );
            let screen = crit.screen.screen();
            let row = screen.rows(0, screen.size().1).next().unwrap();
            assert!(!row.contains("crit界 · "), "{row}");
            for title in ["界 omp", "codex"] {
                let (before, _) = row.split_once(title).expect(&row);
                let start = before.width();
                for column in start..start + title.width() {
                    let cell = screen.cell(0, column as u16).unwrap();
                    if cell.is_wide_continuation() {
                        continue;
                    }
                    assert!(
                        !cell.underline(),
                        "unexpected underline at {column} in {row}"
                    );
                    assert_eq!(cell.bold(), title == active, "weight at {column} in {row}");
                    if title != active || !no_color.is_empty() {
                        assert_eq!(cell.bgcolor(), vt100::Color::Default);
                    }
                }
            }
            if no_color.is_empty() {
                // Once the expanding fill reaches the trailing padding, the entire title is tinted.
                let (before, _) = row.split_once(active).unwrap();
                let start = before.width();
                let end = start + active.width();
                let tint = vt100::Color::Rgb(64, 54, 63);
                drive_screen_until(
                    &mut crit.writer,
                    &crit.rx,
                    &mut crit.screen,
                    b"",
                    |screen| screen.cell(0, end as u16).unwrap().bgcolor() == tint,
                );
                for column in start..=end {
                    let cell = crit.screen.screen().cell(0, column as u16).unwrap();
                    if !cell.is_wide_continuation() {
                        assert_eq!(cell.bgcolor(), tint, "settled color at column {column}");
                    }
                }
            }
        }
    }
}

#[test]
fn terminal_split_tabs_keep_their_pair_and_processes_across_navigation() {
    for origin in ["home", "folder", "git"] {
        for (split_key, vertical) in [
            (b"\x1b[44;6u".as_slice(), true),
            (b"\x1b[46;6u".as_slice(), false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let home = directory.path().canonicalize().unwrap();
            let cwd = if origin == "home" {
                home.clone()
            } else {
                let folder = home.join(origin);
                std::fs::create_dir(&folder).unwrap();
                folder
            };
            if origin == "git" {
                git_output(&cwd, &["init", "--initial-branch=main"]);
                git_output(
                    &cwd,
                    &[
                        "-c",
                        "user.name=Crit Test",
                        "-c",
                        "user.email=test@localhost",
                        "commit",
                        "--allow-empty",
                        "-m",
                        "test",
                    ],
                );
            }
            let mut crit = Crit::start(&home, &cwd, &["--fresh", "--agent", "shell"], &[]);
            crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
            // Compare the labels independently of which view is selected.
            let tab_strip =
                |screen: &str| screen.lines().next().unwrap_or_default().replace('▎', " ");
            let initialize = |crit: &mut Crit, side: &str, expected_cwd: &std::path::Path| {
                // Shell-local state and the real PID distinguish a resumed process from
                // a replacement shell, even when both tabs opened the same Home folder.
                let command = format!(
                    "PAIR_TOKEN={side}-token; printf '%s\\n%s\\n%s\\n' \"$$\" \"$PWD\" \"$PAIR_TOKEN\" > \"$HOME/{side}.state\"; printf '\\033[2J\\033[Hpane-%s:%s\\n' {side} \"$PAIR_TOKEN\"\r"
                );
                let marker = format!("pane-{side}:{side}-token");
                crit.drive(command.as_bytes(), |screen| screen.contains(&marker));
                let state = std::fs::read_to_string(home.join(format!("{side}.state"))).unwrap();
                let fields: Vec<_> = state.lines().collect();
                assert_eq!(fields.len(), 3);
                assert!(fields[0].parse::<u32>().unwrap() > 0);
                assert_eq!(fields[1], expected_cwd.to_str().unwrap());
                assert_eq!(fields[2], format!("{side}-token"));
                state
            };
            let layout_ready = |screen: &str, paired: bool| {
                screen.contains("pane-primary:primary-token") == paired
                    && screen.contains("pane-secondary:secondary-token") == paired
                    && screen.contains("pane-third:third-token") != paired
                    && screen
                        .lines()
                        .skip(1)
                        .map(|line| line.matches("shell #").count())
                        .sum::<usize>()
                        == if paired { 2 } else { 0 }
            };
            let assert_orientation = |screen: &str| {
                let position = |marker: &str| {
                    screen
                        .lines()
                        .enumerate()
                        .find_map(|(row, line)| {
                            line.find(marker)
                                .map(|column| (row, line[..column].chars().count()))
                        })
                        .unwrap_or_else(|| panic!("missing {marker}, {origin}:\n{screen}"))
                };
                let primary = position("pane-primary:primary-token");
                let secondary = position("pane-secondary:secondary-token");
                if vertical {
                    assert_eq!(primary.0, secondary.0, "{origin}:\n{screen}");
                    assert!(primary.1 < secondary.1, "{origin}:\n{screen}");
                } else {
                    assert!(primary.0 < secondary.0, "{origin}:\n{screen}");
                    assert_eq!(primary.1, secondary.1, "{origin}:\n{screen}");
                }
            };
            let primary = initialize(&mut crit, "primary", &cwd);
            let pair_tab = tab_strip(&crit.screen.screen().contents());
            assert!(pair_tab.contains(cwd.file_name().unwrap().to_str().unwrap()));
            assert!(!pair_tab.contains("shell #"));
            crit.drive(split_key, |screen| {
                screen.lines().skip(1).any(|line| line.contains("shell #"))
            });
            let secondary = initialize(&mut crit, "secondary", &cwd);
            assert_ne!(primary.lines().next(), secondary.lines().next());
            crit.drive(b"", |screen| layout_ready(screen, true));
            assert_orientation(&crit.screen.screen().contents());
            assert_eq!(tab_strip(&crit.screen.screen().contents()), pair_tab);

            // Home is a third independent instance, including when the pair also
            // lives in Home. Other cases cross from a plain/Git folder into Home.
            crit.drive(b"\x1b[116;6u", new_tab_launcher);
            crit.drive(b"\r", |screen| {
                // The picker may report a pending open over the old shell, which
                // also has this prompt. Wait for the newly selected Home tab.
                tab_strip(screen) != pair_tab
                    && !new_tab_launcher(screen)
                    && !screen.contains("pane-primary:primary-token")
                    && !screen.contains("pane-secondary:secondary-token")
                    && screen.contains("CRIT_TEST>")
            });
            let third = initialize(&mut crit, "third", &home);
            assert_ne!(primary.lines().next(), third.lines().next());
            assert_ne!(secondary.lines().next(), third.lines().next());
            crit.drive(b"", |screen| layout_ready(screen, false));
            let all_tabs = tab_strip(&crit.screen.screen().contents());
            assert_ne!(all_tabs, pair_tab);
            assert!(all_tabs.contains(cwd.file_name().unwrap().to_str().unwrap()));
            assert!(all_tabs.contains(home.file_name().unwrap().to_str().unwrap()));
            if cwd == home {
                assert!(all_tabs.contains("· 2"), "{all_tabs}");
            }
            // Traverse all sessions and verify the actual shell state and both visible peers.
            for (visit, (key, side, expected)) in [
                (b"\x1b[9;5u".as_slice(), "primary", &primary),
                (b"\x1b[9;5u".as_slice(), "secondary", &secondary),
                (b"\x1b[9;5u".as_slice(), "third", &third),
                (b"\x1b[9;6u".as_slice(), "secondary", &secondary),
                (b"\x1b[9;6u".as_slice(), "primary", &primary),
                (b"\x1b[9;6u".as_slice(), "third", &third),
            ]
            .into_iter()
            .enumerate()
            {
                let paired = side != "third";
                let command = format!(
                    "printf '%s\\n%s\\n%s\\n' \"$$\" \"$PWD\" \"$PAIR_TOKEN\" > \"$HOME/probe.state\"; printf '\\033[2J\\033[Hpane-%s:%s\\nvisit-%s:done\\n' {side} \"$PAIR_TOKEN\" {visit}\r"
                );
                let mut input = key.to_vec();
                input.extend_from_slice(command.as_bytes());
                let marker = format!("visit-{visit}:done");
                crit.drive(&input, |screen| {
                    screen.contains(&marker) && layout_ready(screen, paired)
                });
                assert_eq!(
                    &std::fs::read_to_string(home.join("probe.state")).unwrap(),
                    expected,
                    "{origin}, vertical={vertical}, visit={visit}, focused={side}",
                );
                let contents = crit.screen.screen().contents();
                assert_eq!(tab_strip(&contents), all_tabs, "{origin}:\n{contents}");
                if paired {
                    assert_orientation(&contents);
                }
            }
        }
    }
}

#[test]
fn folder_launcher_and_standalone_picker_open_the_selected_program_in_place() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    let projects = home.join(if cfg!(target_os = "macos") {
        "code"
    } else {
        "development"
    });
    let original = home.join("original-project");
    let absolute = home.join("chosen folder");
    let relative = home.join("relative folder");
    for path in [&projects, &original, &absolute, &relative] {
        std::fs::create_dir(path).unwrap();
    }
    seed_snapshot(
        &home,
        &serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "projects": [{
                "workspaces": [{
                    "path": original,
                    "source": null,
                    "sessions": [{"kind": "shell", "resume": null}],
                    "selected": 0
                }],
                "active": 0,
                "secondary": null,
                "focus_secondary": false,
                "layout": "full",
                "split_ratio": 5000
            }],
            "active_project": 0,
            "native_keys": false,
            "agent_cpu_limited": false,
            "agent_cpu_percent": 50
        }))
        .unwrap(),
    );
    // Restore a shell, but keep the default agent OMP: choosing Terminal must not start it.
    let mut crit = Crit::start(&home, &original, &[], &[]);
    let folder_picker =
        |screen: &str| screen.contains("Open project") && screen.contains("Local  GitHub  GitLab");
    let launcher_folder = |screen: &str| screen.contains("Filter or enter a path");
    let terminal = |screen: &str| {
        screen.contains("CRIT_TEST> ")
            && !folder_picker(screen)
            && !agent_picker(screen)
            && !screen.contains("New tab")
            && !screen.contains("Opening")
    };
    crit.drive(b"", terminal);
    crit.drive(
        b"ORDER_KEEP=still-here; printf 'order-%s\\n' initialized\r",
        |screen| screen.contains("order-initialized"),
    );
    crit.drive(b"\x1b[116;6u", new_tab_launcher);
    crit.drive(b"\x1b[D\x1b[B\r", launcher_folder);
    crit.drive(b"\x1b", new_tab_launcher);
    crit.drive(b"\x1b", terminal);
    // Directly opening a folder from the command palette still offers a program after the path.
    crit.drive(b"\x1b[112;6u\r", folder_picker);
    crit.drive(format!("{}\r", absolute.display()).as_bytes(), agent_picker);
    crit.drive(b"\x1b", terminal);
    crit.drive(
        b"[ \"$PWD\" -ef \"$HOME/original-project\" ] && printf 'folder-kept:%s\\n' \"$ORDER_KEEP\"\r",
        |screen| screen.contains("folder-kept:still-here"),
    );

    crit.drive(b"\x1b[116;6u", new_tab_launcher);
    crit.drive(b"\x1b[D\x1b[B\r", launcher_folder);
    crit.drive(format!("{}\r", absolute.display()).as_bytes(), terminal);
    let verify_folder = |crit: &mut Crit, destination: &std::path::Path| {
        let expected = format!(
            "folder-opened:{}",
            destination.strip_prefix(&home).unwrap().display()
        );
        crit.drive(
            b"printf 'folder-opened:%s\\n' \"${PWD#\"$HOME\"/}\"\r",
            |screen| screen.contains(&expected),
        );
    };
    verify_folder(&mut crit, &absolute);
    crit.drive(b"\x1b[112;6u\r", folder_picker);
    crit.drive(b"../relative folder\r", agent_picker);
    crit.drive(b"\x1b[F\r", terminal);
    verify_folder(&mut crit, &relative);
}

#[test]
fn empty_workspace_keeps_native_shortcuts_in_the_automatic_shell() {
    let home = tempfile::tempdir().unwrap();
    seed_snapshot(
        home.path(),
        br#"{"version":1,"projects":[],"active_project":0,"native_keys":true}"#,
    );
    let mut crit = Crit::start(home.path(), home.path(), &[], &[]);
    crit.drive(b"", |screen| {
        screen.contains("CRIT_TEST>") && screen.contains("Pane keys")
    });
}

#[test]
fn restored_workspace_still_opens_explicit_repo() {
    verify_explicit_repo_after_restore(false);
    verify_explicit_repo_after_restore(true);
}

fn verify_explicit_repo_after_restore(already_open: bool) {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().canonicalize().unwrap();
    let restored = home_path.join("alpha-restored");
    std::fs::create_dir(&restored).unwrap();
    let requested = if already_open {
        restored.clone()
    } else {
        let path = home_path.join("bravo-requested");
        std::fs::create_dir(&path).unwrap();
        path
    };
    seed_snapshot(
        &home_path,
        &serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "projects": [{
                "workspaces": [{
                    "path": restored,
                    "source": null,
                    "sessions": [{"kind": "shell", "resume": null}],
                    "selected": 0
                }],
                "active": 0,
                "secondary": null,
                "focus_secondary": false,
                "layout": "full",
                "split_ratio": 5000
            }],
            "active_project": 0,
            "native_keys": false
        }))
        .unwrap(),
    );
    let mut crit = Crit::start(
        &home_path,
        &home_path,
        &["--repo", requested.to_str().unwrap(), "--agent", "shell"],
        &[],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    let contents = crit.screen.screen().contents();
    let tabs = contents.lines().next().unwrap();
    assert!(
        tabs.contains("alpha-restored")
            && (already_open || tabs.contains("bravo-requested"))
            && !tabs.contains("shell #"),
        "the restored project and the requested folder must both be tabs: {tabs}"
    );
    // The requested folder is the one the visible shell runs in.
    let expected = format!("opened-in:{}", requested.display());
    crit.drive(b"printf 'opened-%s:%s\\n' in \"$PWD\"\r", |screen| {
        screen.contains(&expected)
    });
}

#[test]
fn startup_reports_a_broken_scratch_lease_without_tmp_usage() {
    let home = tempfile::tempdir().unwrap();
    // A directory in place of the lease file prevents Crit from locking its scratch root.
    std::fs::create_dir_all(home.path().join("sandbox/.crit-lock")).unwrap();
    let mut crit = Crit::start(home.path(), home.path(), &["--fresh"], &[]);
    crit.drive(b"", |screen| screen.contains("Cannot use scratch at"));
    let message = crit.screen.screen().contents();
    assert!(!message.contains("/tmp is RAM-backed"), "{message}");
    crit.drive(b"\r", |screen| screen.contains("New terminal"));
}

#[test]
fn startup_recovery_warning_blocks_input_until_dismissed_and_preserves_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().canonicalize().unwrap();
    seed_snapshot(&home_path, b"{broken");
    let mut crit = Crit::start(&home_path, &home_path, &[], &[]);
    crit.drive(b"", |screen| {
        screen.contains("Saved workspace could not be loaded")
            && screen.contains("Enter")
            && screen.contains("Esc")
    });
    crit.writer.write_all(b"ordinary input").unwrap();
    crit.writer.flush().unwrap();
    crit.settle();
    crit.drive(b"\x1b", |screen| {
        !screen.contains("Saved workspace could not be loaded") && screen.contains("New terminal")
    });
    crit.drive(b"\r", |screen| screen.contains("CRIT_TEST>"));
    crit.drive(b"printf 'recovery-%s\\n' dismissed\r", |screen| {
        screen.contains("recovery-dismissed")
    });
    assert_eq!(
        std::fs::read(home_path.join(".local/state/crit/workspace.json")).unwrap(),
        b"{broken"
    );
}

fn wait_for_file(path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now() < deadline, "missing {}", path.display());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn updater_failures_and_dns_retries_never_interrupt_shell_input() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    std::fs::create_dir(home.join(".gemini")).unwrap();
    std::fs::write(home.join(".gemini/settings.json"), "{bad").unwrap();
    let failed = "#!/bin/sh\necho refused >&2\nexit 1\n";
    let omp = r#"#!/bin/sh
case "$1" in
  config) echo '{"value":false}' ;;
  update)
    echo update >> "$HOME/attempts"
    echo "Current version: 19.5.1"
    echo "Failed to check for updates: getaddrinfo EAI_AGAIN build.stencil.so" >&2
    exit 1 ;;
esac
"#;
    let mut crit = Crit::start(
        home,
        home,
        &["--fresh", "--agent", "shell"],
        &[
            ("opencode", failed),
            ("codex", failed),
            ("claude", failed),
            ("gemini", failed),
            ("omp", omp),
        ],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    let log = home.join(".local/state/crit/agent-updates/last.log");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.contains("EAI_AGAIN")
            && ["OMP", "OpenCode", "Codex CLI", "Claude Code", "Gemini CLI"]
                .iter()
                .all(|name| text.contains(&format!("{name} update failed")))
        {
            break;
        }
        assert!(Instant::now() < deadline, "{text}");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        std::fs::read_to_string(home.join("attempts")).unwrap(),
        "update\nupdate\n"
    );
    crit.drive(b"printf 'first-%s\\n' command\r", |s| {
        s.contains("first-command")
    });
    assert!(!crit.screen.screen().contents().contains("Enter dismiss"));
}

#[test]
fn omp_auto_install_owns_updates_and_does_not_wait_for_other_tools() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let omp = r#"#!/bin/sh
case "$*" in
  'config get update.auto --json') echo '{"key":"update.auto","value":true}'; exit 0 ;;
  update) : > "$HOME/duplicate"; exit 1 ;;
esac
echo "omp-window-ready"
exec /bin/sleep 30
"#;
    let other = r#"#!/bin/sh
: > "$HOME/other-started"
while [ ! -e "$HOME/go" ]; do /bin/sleep 0.02; done
echo refused >&2
exit 1
"#;
    let mut crit = Crit::start(
        home,
        home,
        &["--fresh", "--agent", "omp"],
        &[("omp", omp), ("claude", other)],
    );
    wait_for_file(&home.join("other-started"));
    crit.drive(b"", |s| s.contains("omp-window-ready"));
    std::fs::write(home.join("go"), "").unwrap();
    assert!(!home.join("duplicate").exists());
}

#[test]
fn shell_works_during_an_install_but_its_agent_launcher_waits() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let omp = r#"#!/bin/sh
case "$1" in
  config) echo '{"value":false}' ;;
  update)
    : > "$HOME/updating"
    while [ ! -e "$HOME/go" ]; do /bin/sleep 0.02; done
    : > "$HOME/updated" ;;
  *)
    [ -e "$HOME/updated" ] || : > "$HOME/early"
    echo "updated-agent-ready" ;;
esac
"#;
    let mut crit = Crit::start(
        home,
        home,
        &["--fresh", "--agent", "shell"],
        &[("omp", omp)],
    );
    wait_for_file(&home.join("updating"));
    crit.drive(b"", |s| s.contains("CRIT_TEST>"));
    crit.drive(b"printf 'usable-%s\\n' now\r", |s| s.contains("usable-now"));
    crit.writer.write_all(b"omp --version\r").unwrap();
    crit.writer.flush().unwrap();
    crit.settle();
    std::fs::write(home.join("go"), "").unwrap();
    crit.drive(b"", |s| s.contains("updated-agent-ready"));
    assert!(!home.join("early").exists());
}

#[test]
fn settings_editor_saves_or_cancels_without_starting_the_workspace() {
    let marker = "#!/bin/sh\n: > \"$HOME/agent-started\"\nexit 1\n";
    for (finish, save) in [(b"\r".as_slice(), true), (b"\x1b", false), (b"\x03", false)] {
        let home = tempfile::tempdir().unwrap();
        let mut crit = Crit::start(
            home.path(),
            home.path(),
            &["settings"],
            &[("omp", marker), ("opencode", marker)],
        );
        crit.drive(b"", |screen| {
            ["OMP", "Codex", "Claude", "Gemini", "OpenCode"]
                .iter()
                .all(|agent| screen.contains(agent))
        });
        // Disable OMP, then make Codex the default. Both changes stay in the draft until saved.
        crit.writer.write_all(b" \x1b[Bd").unwrap();
        crit.writer.write_all(finish).unwrap();
        crit.writer.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = crit._child.0.try_wait().unwrap() {
                assert!(status.success(), "{status:?}");
                break;
            }
            assert!(Instant::now() < deadline, "settings editor did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        let settings = home.path().join(".config/crit/settings.json");
        if save {
            let profile: serde_json::Value =
                serde_json::from_slice(&std::fs::read(settings).unwrap()).unwrap();
            assert_eq!(profile["enabled"], serde_json::json!(["codex", "opencode"]));
        } else {
            assert!(!settings.exists(), "cancel saved the draft");
        }
        assert!(!home.path().join("agent-started").exists());
        assert!(
            !home
                .path()
                .join(".local/state/crit/workspace.lock")
                .exists()
        );
    }
}

#[test]
fn slash_settings_applies_to_new_tabs_without_an_omp_agent() {
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join(".config/crit");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("settings.json");
    std::fs::write(&path, br#"{"enabled":["opencode"]}"#).unwrap();
    let mut crit = Crit::start(
        home.path(),
        home.path(),
        &["--fresh", "--agent", "shell"],
        &[(
            "omp",
            "#!/bin/sh\n[ \"$1\" = config ] && exit 1\n[ \"$1\" = update ] && exit 0\n: > \"$HOME/omp-started\"\nexit 1\n",
        )],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    crit.drive(b"\x1bOP/settings\r", |screen| {
        screen.contains("Gemini") && screen.contains("Claude")
    });
    // From OpenCode, the previous row is Gemini. Make it the new default.
    crit.drive(b"\x1b[Ad\r", |screen| !screen.contains("Gemini"));
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        settings["enabled"],
        serde_json::json!(["gemini", "opencode"])
    );
    let program = |label: &'static str| {
        move |screen: &str| {
            new_tab_launcher(screen)
                && screen
                    .lines()
                    .any(|line| line.contains("Program") && line.contains(label))
        }
    };
    crit.drive(b"\x1b[116;6u", program("Gemini"));
    for enabled in ["OpenCode", "Terminal", "Gemini"] {
        crit.drive(b"\x1b[C", program(enabled));
    }
    // A standalone settings editor can also change the active profile while Crit is open.
    crit.drive(b"\x1b", |screen| !new_tab_launcher(screen));
    std::fs::write(&path, br#"{"enabled":["claude"]}"#).unwrap();
    crit.drive(b"\x1b[116;6u", program("Claude"));
    for enabled in ["Terminal", "Claude"] {
        crit.drive(b"\x1b[C", program(enabled));
    }
    assert!(!home.path().join("omp-started").exists());
}

const RECONNECT_TMUX: &str = r#"#!/bin/sh
case "$5" in
  display-message) echo 0 ;;
  start-server)
    echo "joined existing workspace"
    exec /bin/sleep 30 ;;
  *) exit 2 ;;
esac
"#;

#[test]
fn reconnect_checks_installed_agents_even_in_a_shell_only_profile() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let config = home.join(".config/crit");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("settings.json"), r#"{"enabled":[]}"#).unwrap();
    let omp = r#"#!/bin/sh
if [ "$1" = config ]; then echo '{"value":false}'; exit 0; fi
[ "$*" = update ] || exit 1
/bin/sleep 0.05
echo updated >> "$HOME/updated"
"#;
    for args in [&[][..], &["resume"][..], &["attach"][..]] {
        let mut crit = Crit::start(home, home, args, &[("omp", omp), ("tmux", RECONNECT_TMUX)]);
        crit.drive(b"", |s| s.contains("joined existing workspace"));
        let marker = home.join("updated");
        file_until(&marker, |log| log == "updated\n");
        std::fs::remove_file(marker).unwrap();
    }
}

#[test]
fn relaunch_retries_a_probe_interrupted_before_install() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let opencode = r#"#!/bin/sh
set -eu
case "$*" in
  --version)
    echo probe >> "$HOME/log"
    if [ ! -f "$HOME/probing" ]; then
        : > "$HOME/probing"
        while [ ! -f "$HOME/release" ]; do /bin/sleep 0.02; done
    fi
    echo 2.0.0-test ;;
  upgrade) echo upgrade >> "$HOME/log"; : > "$HOME/updated" ;;
  *) exit 1 ;;
esac
"#;
    let mut first = Crit::start(
        home,
        home,
        &["--fresh", "--agent", "shell"],
        &[("opencode", opencode)],
    );
    first.drive(b"", |s| s.contains("CRIT_TEST>"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !home.join("probing").exists() {
        assert!(Instant::now() < deadline, "probe never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut next = Crit::start(home, home, &["attach"], &[("tmux", RECONNECT_TMUX)]);
    next.drive(b"", |s| s.contains("joined existing workspace"));
    let pid = first._child.0.process_id().unwrap();
    assert_eq!(unsafe { libc::kill(pid as _, libc::SIGKILL) }, 0);
    first._child.0.wait().unwrap();
    std::fs::write(home.join("release"), "").unwrap();
    file_until(&home.join("log"), |log| log == "probe\nprobe\nupgrade\n");
}

#[test]
fn relaunch_waits_for_an_install_that_outlived_its_window() {
    let omp = r#"#!/bin/sh
set -eu
if [ "$1" = config ]; then echo '{"value":false}'; exit 0; fi
[ "$*" = update ]
[ ! -d /dev/fd/0 ] || exit 2
echo started >> "$HOME/installs"
remaining=500
while [ ! -e "$HOME/finish" ]; do
    [ "$remaining" -gt 0 ] || exit 9
    remaining=$((remaining - 1))
    /bin/sleep 0.02
done
echo done >> "$HOME/installs"
: > "$HOME/updated"
"#;
    for abrupt in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let installs = home.join("installs");
        let args = ["--fresh", "--agent", "omp"];
        let checking = |s: &str| s.contains("Checking for updates...");
        let mut first = Crit::start(home, home, &args, &[("omp", omp)]);
        first.drive(b"", checking);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !installs.exists() {
            assert!(Instant::now() < deadline, "installer never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        if abrupt {
            let pid = first._child.0.process_id().unwrap();
            assert_eq!(unsafe { libc::kill(pid as _, libc::SIGKILL) }, 0);
        } else {
            first.writer.write_all(b"\x1b").unwrap();
            first.writer.flush().unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = first._child.0.try_wait().unwrap() {
                assert_eq!(status.success(), !abrupt);
                break;
            }
            assert!(Instant::now() < deadline, "quit blocked on the installer");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(first);
        let lease = std::fs::File::open(home.join(".local/state/crit/agent-updates")).unwrap();
        assert!(matches!(
            lease.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));

        // The running workspace shows at once, whatever is still installing.
        let mut next = Crit::start(home, home, &["attach"], &[("tmux", RECONNECT_TMUX)]);
        next.drive(b"", |s| s.contains("joined existing workspace"));
        assert_eq!(std::fs::read_to_string(&installs).unwrap(), "started\n");
        std::fs::write(home.join("finish"), "").unwrap();
        file_until(&installs, |log| log == "started\ndone\n");
        // The attached client must not keep the old update lock.
        let deadline = Instant::now() + Duration::from_secs(5);
        while lease.try_lock().is_err() {
            assert!(Instant::now() < deadline, "the client kept the update lock");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn opencode_auto_update_runs_even_for_a_shell_launch() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".config/opencode");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("opencode.json"), r#"{"update":"auto"}"#).unwrap();
    let probe = r#"#!/bin/sh
case "$1" in
    --version) echo 2.0.0-test ;;
    upgrade) : > "$HOME/check-ran" ;;
    *) exit 1 ;;
esac
"#;
    let mut crit = Crit::start(
        home.path(),
        home.path(),
        &["--fresh", "--agent", "shell"],
        &[("opencode", probe)],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    wait_for_file(&home.path().join("check-ran"));
}

#[test]
fn fresh_and_restored_panes_use_each_agents_update_policy() {
    use std::os::unix::fs::PermissionsExt;
    let old = r#"#!/bin/sh
case "$1" in
  config) echo '{"value":false}'; exit 0;;
  --version) echo 2.0.0-test; exit 0;;
  api) printf '{"data":[],"cursor":{"next":null}}'; exit 0;;
  update|upgrade)
    : > "$HOME/updater-started"
    remaining=500
    while [ ! -e "$HOME/install-go" ]; do
      [ "$remaining" -gt 0 ] || exit 9
      remaining=$((remaining - 1))
      /bin/sleep 0.01
    done
    /bin/mv "$HOME/new-agent" "$0"
    exit 0;;
  *)
    : > "$HOME/old-agent-started"
    printf 'AGENT-VERSION=old\n'
    exec /bin/sleep 30;;
esac
"#;
    let new = r#"#!/bin/sh
case "$1" in
  --version) echo 2.0.1-test; exit 0;;
  api) printf '{"data":[],"cursor":{"next":null}}'; exit 0;;
esac
: > "$HOME/new-agent-started"
printf 'AGENT-VERSION=updated\n'
exec /bin/sleep 30
"#;
    for kind in ["omp", "claude", "opencode"] {
        for restore in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let home_path = home.path().canonicalize().unwrap();
            let config = home_path.join(".config/crit");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(
                config.join("settings.json"),
                r#"{"enabled":["omp","claude","opencode"]}"#,
            )
            .unwrap();
            std::fs::write(home_path.join("new-agent"), new).unwrap();
            std::fs::set_permissions(
                home_path.join("new-agent"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            if restore {
                seed_snapshot(
                    &home_path,
                    &serde_json::to_vec(&serde_json::json!({
                        "version": 1,
                        "projects": [{
                            "workspaces": [{
                                "path": home_path,
                                "source": null,
                                "sessions": [{"kind": kind, "resume": null}],
                                "selected": 0
                            }],
                            "active": 0,
                            "secondary": null,
                            "focus_secondary": false,
                            "layout": "full",
                            "split_ratio": 5000
                        }],
                        "active_project": 0,
                        "native_keys": false
                    }))
                    .unwrap(),
                );
            }
            let direct = ["--fresh", "--agent", kind];
            let args = if restore { &[][..] } else { &direct[..] };
            let mut crit = Crit::start(&home_path, &home_path, args, &[(kind, old)]);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !home_path.join("updater-started").exists() {
                assert!(Instant::now() < deadline, "{kind}, restore={restore}");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                !home_path.join("old-agent-started").exists(),
                "{kind} started before its update, restore={restore}"
            );
            assert!(!home_path.join("new-agent-started").exists());
            let wave_head = |screen: &str| {
                let (_, progress) = screen.split_once("Checking for updates...")?;
                let levels = ['⣿', '⣶', '⣤', '⣀', '·'];
                let wave: Vec<_> = progress.chars().filter(|c| levels.contains(c)).collect();
                let head = wave.iter().position(|&c| c == '⣿')?;
                (wave.len() == 12
                    && wave.iter().enumerate().all(|(col, &glyph)| {
                        glyph == levels[col.abs_diff(head).min(levels.len() - 1)]
                    }))
                .then_some(head)
            };
            crit.drive(b"", |screen| wave_head(screen).is_some());
            let first = wave_head(&crit.screen.screen().contents()).unwrap();
            crit.drive(b"", |screen| {
                wave_head(screen).is_some_and(|head| head != first)
            });
            std::fs::write(home_path.join("install-go"), "").unwrap();
            crit.drive(b"", |screen| screen.contains("AGENT-VERSION=updated"));
            assert!(home_path.join("new-agent-started").exists());
            assert!(
                !home_path.join("old-agent-started").exists(),
                "{kind} used the old executable, restore={restore}"
            );
        }
    }
}

#[test]
fn offload_picker_and_tab_closure_preserve_the_terminal_viewport() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().canonicalize().unwrap();
    let project = home_path.join("original-project");
    std::fs::create_dir(&project).unwrap();
    // Record each interactive shell's viewport before it prints its first prompt.
    let startup = home_path.join("shell-init");
    std::fs::write(&startup, "/bin/stty size >> \"$HOME/startup-sizes\"\n").unwrap();
    let mut crit = Crit::start_with_env(
        &home_path,
        &project,
        &["--fresh", "--agent", "shell"],
        &[],
        &[("ENV", startup.to_str().unwrap())],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    // A program running in this shell uses the same width in its alternate screen.
    // L lands in the last PTY column and R wraps to the first column on the next row.
    drive_screen_until(
        &mut crit.writer,
        &crit.rx,
        &mut crit.screen,
        b"printf '\\033[?1049h\\033[2J\\033[H%156sR' L; read -r answer; printf '\\033[?1049l'\r",
        |screen| screen.cell(3, 2).unwrap().contents() == "R" && screen.cursor_position() == (3, 3),
    );
    let screen = crit.screen.screen();
    assert_eq!(screen.cell(2, 157).unwrap().contents(), "L");
    for x in [0, 1, 158, 159] {
        assert!(screen.cell(2, x).unwrap().contents().trim().is_empty());
    }
    crit.drive(b"\r", |screen| screen.contains("CRIT_TEST>"));
    let sizes = home_path.join("pane-sizes");
    let resized = home_path.join("pane-resized");
    let prepare = format!(
        "trap 'printf resized >> \"{}\"' WINCH; /bin/stty size > '{}'; printf 'pane-%s\\n' prepared\r",
        resized.display(),
        sizes.display()
    );
    crit.drive(prepare.as_bytes(), |screen| {
        screen.contains("pane-prepared")
    });
    assert_eq!(std::fs::read_to_string(&sizes).unwrap().trim(), "22 156");
    crit.drive(b"printf '\\033[1;1Htop-%s\\033[2;1H' content\r", |screen| {
        let mut lines = screen.lines().skip(1);
        lines.next().is_some_and(|rule| rule == "─".repeat(160))
            && lines
                .next()
                .is_some_and(|body| body.starts_with("  top-content"))
    });
    for (close, marker) in [
        (None, "initial"),
        (Some(b"\x1bOQ".as_slice()), "offload-closed"),
        (Some(b"\x1b".as_slice()), "offload-escaped"),
    ] {
        if let Some(close) = close {
            crit.drive(b"\x1bOQ", |screen| screen.contains("Offload jobs"));
            crit.drive(close, |screen| !screen.contains("Offload jobs"));
        }
        let command = format!(
            "/bin/stty size >> '{}'; printf '\\033[999;1Hbottom-%s\\033[1;1H' '{marker}'\r",
            sizes.display()
        );
        crit.drive(command.as_bytes(), |screen| {
            screen
                .lines()
                .nth(23)
                .is_some_and(|row| row.contains(&format!("bottom-{marker}")))
        });
    }
    crit.drive(b"\x1b[116;6u\r", |screen| {
        screen.contains("CRIT_TEST>") && !screen.contains("bottom-offload-escaped")
    });
    assert_eq!(
        std::fs::read_to_string(home_path.join("startup-sizes")).unwrap(),
        "22 156\n22 156\n"
    );
    crit.drive(b"\x1b[113;6u", |screen| {
        screen.contains("Yes, delete worktree")
    });
    crit.drive(b"\x1b[H\r", |screen| {
        screen.contains("bottom-offload-escaped")
    });
    let command = format!(
        "/bin/stty size >> '{}'; printf '\\033[999;1Hbottom-%s\\033[1;1H' after-close\r",
        sizes.display()
    );
    crit.drive(command.as_bytes(), |screen| {
        screen
            .lines()
            .nth(23)
            .is_some_and(|row| row.contains("bottom-after-close"))
    });
    crit.settle();
    assert!(
        std::fs::read_to_string(&sizes)
            .unwrap()
            .lines()
            .all(|size| size == "22 156"),
        "a routine operation changed the full-height pane size"
    );
    assert!(
        !resized.exists(),
        "a routine operation sent SIGWINCH to the surviving pane"
    );
}

#[test]
fn restore_checks_every_opencode_chat_with_one_api_page() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().canonicalize().unwrap();
    let project = home_path.join("restored-chats");
    std::fs::create_dir(&project).unwrap();
    let log = home_path.join("opencode-api.log");
    let chats: Vec<_> = (1..=5).map(|number| format!("ses_{number}")).collect();
    seed_snapshot(
        &home_path,
        &serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "projects": [{
                "workspaces": [{
                    "path": project,
                    "source": null,
                    "sessions": chats
                        .iter()
                        .map(|chat| serde_json::json!({"kind": "opencode", "resume": chat}))
                        .collect::<Vec<_>>(),
                    "selected": 0
                }],
                "active": 0,
                "secondary": null,
                "focus_secondary": false,
                "layout": "full",
                "split_ratio": 5000
            }],
            "active_project": 0,
            "native_keys": false
        }))
        .unwrap(),
    );
    // The V2 global session API lists every saved chat in one page. Log each call;
    // the custom-build upgrade check returns at once and the agent stays alive.
    let rows = serde_json::to_string(
        &chats
            .iter()
            .map(|chat| serde_json::json!({"id": chat}))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let opencode = format!(
        "#!/bin/sh\ncase \"$1\" in\n  api) echo \"$*\" >> '{}'; printf '%s' '{{\"data\":{rows},\"cursor\":{{\"next\":null}}}}';;\n  --version) echo 999.0.0;;\n  upgrade) exit 0;;\n  *) exec /bin/sleep 30;;\nesac\n",
        log.display()
    );
    let mut crit = Crit::start(&home_path, &home_path, &[], &[("opencode", &opencode)]);
    crit.drive(b"", |screen| {
        screen
            .lines()
            .next()
            .is_some_and(|tabs| tabs.matches("opencode #").count() == chats.len())
    });
    let queries = std::fs::read_to_string(&log).unwrap();
    assert_eq!(queries.lines().count(), 1, "{queries}");
    assert!(
        queries.contains("api session.list --param limit=100 --param order=desc"),
        "{queries}"
    );
}

#[test]
fn restored_omp_panes_open_an_initialized_store() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path();
    seed_snapshot(
        path,
        &serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "projects": [{
                "workspaces": [{
                    "path": path, "source": null, "selected": 0,
                    "sessions": [{"kind":"omp","resume":null}, {"kind":"omp","resume":null}]
                }],
                "active": 0, "secondary": 0, "secondary_session": 1,
                "focus_secondary": false, "layout": "vertical", "split_ratio": 5000
            }],
            "active_project": 0, "native_keys": false
        }))
        .unwrap(),
    );
    let omp = r#"#!/bin/sh
case "$1" in
  config) echo '{"value":true}'; exit 0;;
  update) exit 0;;
  usage)
    /bin/sleep 0.1
    : > "$HOME/store-ready"
    exit 0;;
esac
[ -f "$HOME/store-ready" ] || exit 1
echo "OMP-ready-$CRIT_SESSION"
exec /bin/sleep 30
"#;
    let mut crit = Crit::start(path, path, &[], &[("omp", omp)]);
    crit.drive(b"", |screen| {
        screen.contains("OMP-ready-1") && screen.contains("OMP-ready-2")
    });
}

#[cfg(target_os = "linux")]
#[test]
fn gemini_exit_hooks_restore_chat_switches_in_two_panes_sharing_a_folder() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().canonicalize().unwrap();
    let config = path.join(".config/crit");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("settings.json"), r#"{"enabled":["gemini"]}"#).unwrap();
    let first = "aaaaaaaa-4321-4345-b001-a234567890ab";
    let second = "bbbbbbbb-4321-4345-b002-a234567890ab";
    let project_store = path.join(".gemini/tmp/project");
    let chats = project_store.join("chats");
    std::fs::create_dir_all(&chats).unwrap();
    std::fs::write(project_store.join(".project_root"), path.to_str().unwrap()).unwrap();
    for id in [first, second] {
        std::fs::write(
            chats.join(format!("session-2026-01-01-{}.jsonl", &id[..8])),
            format!("{{\"sessionId\":\"{id}\"}}\n{{\"type\":\"user\",\"content\":\"hello\"}}\n"),
        )
        .unwrap();
    }
    seed_snapshot(
        &path,
        &serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "projects": [{
                "workspaces": [{
                    "path": path, "source": null, "selected": 0,
                    "sessions": [{"kind":"gemini","resume":first}, {"kind":"gemini","resume":second}]
                }],
                "active": 0, "secondary": 0, "secondary_session": 1,
                "focus_secondary": false, "layout": "vertical", "split_ratio": 5000
            }],
            "active_project": 0, "native_keys": false, "agent_cpu_limited": false
        }))
        .unwrap(),
    );
    // Gemini's picker can switch chats silently until its SessionEnd hook.
    let gemini = format!(
        r#"#!/bin/sh
[ "$1" = --approval-mode=yolo ] || exit 1
shift
[ "$1" = --resume ] || exit 1
case "$2" in
    {first}) label=A; switched={second};;
    {second}) label=B; switched={first};;
    *) exit 1;;
esac
hook=$(/usr/bin/python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["hooks"]["SessionEnd"][0]["hooks"][0]["command"])' \
    "$HOME/.gemini/extensions/crit-session-v2/hooks/hooks.json") || exit 1
report() {{ GEMINI_SESSION_ID="$1" /bin/sh -c "$hook" </dev/null >/dev/null; }}
trap 'report "$switched"; exit' TERM
report "$2"
echo "RESUMED-$CRIT_SESSION-$label"
while IFS= read -r line; do :; done
"#
    );
    let mut crit = Crit::start(&path, &path, &[], &[("gemini", &gemini)]);
    crit.drive(b"", |s| {
        s.contains("RESUMED-1-A") && s.contains("RESUMED-2-B")
    });
    // Exercise the shutdown checkpoint directly, regardless of any asynchronous UI alert.
    let pid = crit._child.0.process_id().unwrap() as libc::pid_t;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while crit._child.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "Crit did not finish saving");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(crit);
    let mut reopened = Crit::start(&path, &path, &[], &[("gemini", &gemini)]);
    reopened.drive(b"", |s| {
        s.contains("RESUMED-1-B") && s.contains("RESUMED-2-A")
    });
}

#[cfg(target_os = "linux")]
#[test]
fn claude_managed_and_shell_chats_resume_in_their_own_folders() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().canonicalize().unwrap();
    let project = path.join("project");
    let nested = project.join("shell folder");
    std::fs::create_dir_all(&nested).unwrap();
    let config = path.join(".config/crit");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("settings.json"), r#"{"enabled":["claude"]}"#).unwrap();

    let fixture = r#"#!/bin/sh
set -eu
[ "$1" = update ] && exit 0
/bin/stty sane
hook=''
resumed=''
bypass=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --settings) hook=$2; shift 2 ;;
        --resume) resumed=$2; shift 2 ;;
        --dangerously-skip-permissions) bypass=$((bypass + 1)); shift ;;
        *) exit 1 ;;
    esac
done
[ "$bypass" = 1 ]
case "$PWD" in
    "$HOME/project") id=019d1234-4321-7345-b001-a234567890ab; name=managed ;;
    "$HOME/project/shell folder") id=019d1234-4321-7345-b002-a234567890ab; name=shell ;;
    *) exit 1 ;;
esac
[ -z "$resumed" ] || [ "$resumed" = "$id" ]
state="$HOME/.claude"
chat="$state/projects/shared/$id.jsonl"
/bin/mkdir -p "$state/sessions" "$state/projects/shared"
/usr/bin/python3 - "$$" "$id" "$PWD" "$state" <<'PY'
import json, pathlib, sys
pid, session, cwd, state = sys.argv[1:]
start = pathlib.Path(f'/proc/{pid}/stat').read_text().rsplit(')',1)[1].split()[19]
(pathlib.Path(state)/'sessions'/f'{pid}.json').write_text(json.dumps({
    'pid':int(pid),'procStart':start,'sessionId':session,'cwd':cwd}))
PY
notify() {
    [ -n "$hook" ] || return 0
    /usr/bin/python3 - "$hook" "$1" "$id" "$chat" <<'PY'
import json, subprocess, sys
settings, event, session, chat = sys.argv[1:]
command=json.loads(settings)['hooks'][event][0]['hooks'][0]['command']
subprocess.run(command,shell=True,input=json.dumps({
    'session_id':session,'hook_event_name':event,'transcript_path':chat}),text=True,check=True)
PY
}
if [ -n "$resumed" ]; then
    [ -s "$chat" ]
    printf 'CLAUDE-RESUMED-%s\n' "$name"
else
    printf 'CLAUDE-READY-%s\n' "$name"
fi
while IFS= read -r line; do
    if [ "$line" = message ]; then
        printf 'fixture conversation\n' > "$chat"
        notify UserPromptSubmit
        printf 'CLAUDE-SAVED-%s\n' "$name"
    fi
done
"#;
    let mut crit = Crit::start(
        &path,
        &project,
        &["--fresh", "--agent", "claude"],
        &[("claude", fixture)],
    );
    crit.drive(b"", |s| s.contains("CLAUDE-READY-managed"));
    crit.drive(b"message\r", |s| s.contains("CLAUDE-SAVED-managed"));
    let snapshot = path.join(".local/state/crit/workspace.json");
    let sessions = || -> Option<Vec<serde_json::Value>> {
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&snapshot).ok()?).ok()?;
        data["projects"][0]["workspaces"][0]["sessions"]
            .as_array()
            .cloned()
    };
    // The first prompt must checkpoint while this is still the only pane, without
    // tab changes, other user activity, or waiting for shutdown.
    let wait_for_resume = |index: usize, id: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !sessions().is_some_and(|list| list.get(index).is_some_and(|s| s["resume"] == id)) {
            assert!(
                Instant::now() < deadline,
                "Claude pane {index} was not checkpointed"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for_resume(0, "019d1234-4321-7345-b001-a234567890ab");
    crit.drive(b"\x1b[44;6u", |s| s.contains("CRIT_TEST>"));
    crit.drive(b"cd 'shell folder' && claude\r", |s| {
        s.contains("CLAUDE-READY-shell")
    });
    crit.drive(b"message\r", |s| s.contains("CLAUDE-SAVED-shell"));
    wait_for_resume(1, "019d1234-4321-7345-b002-a234567890ab");
    crit.writer.write_all(b"\x1b[21~y").unwrap();
    crit.writer.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while crit._child.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "Crit did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(crit);
    let selected = sessions().unwrap();
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[1]["kind"], "claude");
    assert_eq!(
        selected[1]["resume"],
        "019d1234-4321-7345-b002-a234567890ab"
    );
    assert_eq!(selected[1]["cwd"], nested.to_str().unwrap());
    let mut reopened = Crit::start(&path, &project, &[], &[("claude", fixture)]);
    reopened.drive(b"", |s| {
        s.contains("CLAUDE-RESUMED-managed") && s.contains("CLAUDE-RESUMED-shell")
    });
}

#[cfg(target_os = "linux")]
#[test]
fn profile_updates_disabled_tools_without_launching_their_chats() {
    let plain = r#"#!/bin/sh
if [ "$1" = --version ]; then echo "codex-cli 0.0.0-dev"; exit 0; fi
[ "$1" = update ] && exit 0
[ -t 0 ] && [ -t 1 ] || exit 1
case "${0##*/}" in
    codex) [ "$#" = 3 ] && [ "$1" = -c ] && [ "$2" = 'tui.terminal_title=["app-name","thread-id"]' ] && [ "$3" = --dangerously-bypass-approvals-and-sandbox ] || exit 1 ;;
    claude) [ "$#" = 3 ] && [ "$1" = --dangerously-skip-permissions ] && [ "$2" = --settings ] || exit 1 ;;
    gemini) [ "$#" = 3 ] && [ "$1" = --approval-mode=yolo ] && [ "$2" = --session-id ] && [ "${#3}" = 36 ] || exit 1 ;;
esac
printf '%s\n' "$PWD" > "$HOME/launched-in"
echo "READY-${0##*/}"
exec /bin/sleep 30
"#;
    let disabled = r#"#!/bin/sh
case "$1" in
    config) echo '{"value":false}' ;;
    --version) echo 2.0.0-test ;;
    update|upgrade) : > "$0.updated" ;;
    *) echo "$0 $*" >> "$HOME/disabled-ran"; exit 1 ;;
esac
"#;
    for kind in ["codex", "claude", "gemini"] {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().canonicalize().unwrap();
        let folder = path.join("work folder");
        std::fs::create_dir(&folder).unwrap();
        let config = path.join(".config/crit");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("settings.json"),
            r#"{"enabled":["codex","claude","gemini"]}"#,
        )
        .unwrap();
        let args = match kind {
            "codex" => vec!["--fresh", "--repo", folder.to_str().unwrap()],
            "claude" => vec!["--fresh", "--agent", kind],
            _ => {
                seed_snapshot(
                    &path,
                    &serde_json::to_vec(&serde_json::json!({
                        "version": 1,
                        "projects": [{
                            "workspaces": [{
                                "path": folder, "source": null, "selected": 1,
                                "sessions": [
                                    {"kind":"opencode","resume":"ses_disabled"},
                                    {"kind":"gemini","resume":null}
                                ]
                            }],
                            "active": 0, "secondary": null, "focus_secondary": false, "layout": "full"
                        }],
                        "active_project": 0, "native_keys": false
                    }))
                    .unwrap(),
                );
                vec![]
            }
        };
        let mut crit = Crit::start(
            &path,
            &folder,
            &args,
            &[(kind, plain), ("opencode", disabled), ("omp", disabled)],
        );
        let ready = format!("READY-{kind}");
        if kind == "gemini" {
            // Dismiss the warning about the disabled pane from the old snapshot.
            crit.drive(b"", |screen| {
                screen.contains("Reopened the saved workspace")
            });
            crit.drive(b"\r", |screen| screen.contains(&ready));
        } else {
            crit.drive(b"", |screen| screen.contains(&ready));
        }
        assert_eq!(
            std::fs::read_to_string(path.join("launched-in"))
                .unwrap()
                .trim_end(),
            folder.to_str().unwrap()
        );
        assert!(!path.join("disabled-ran").exists());
        wait_for_file(&path.join("bin/omp.updated"));
        wait_for_file(&path.join("bin/opencode.updated"));
    }
}

#[test]
fn shell_launchers_apply_unattended_permissions_once_and_only_for_chat() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let config = root.join(".config/crit");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("settings.json"),
        r#"{"enabled":["omp","codex","claude","gemini","opencode"]}"#,
    )
    .unwrap();
    let fixture = r#"#!/bin/sh
if [ -n "$CAPTURE_CASE" ]; then
    printf '%s\n' "$@" > "$HOME/args-$CAPTURE_CASE"
    printf 'captured-launch-%s\n' "$CAPTURE_CASE"
elif [ "$1" = --version ]; then
    echo "codex-cli 0.0.0-dev"
fi
"#;
    let mut crit = Crit::start(
        root,
        root,
        &["--fresh", "--agent", "shell"],
        &[
            ("omp", fixture),
            ("codex", fixture),
            ("claude", fixture),
            ("gemini", fixture),
            ("opencode", fixture),
        ],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    let id = "01a2344b-ab39-7823-be7c-63d86de42a86";
    let cases = [
        ("omp", vec![], Some("--auto-approve")),
        ("omp", vec!["--resume", id], Some("--auto-approve")),
        ("omp", vec!["--approval-mode", "write"], None),
        ("omp", vec!["--approval-mode=always-ask"], None),
        ("omp", vec!["--auto-approve"], None),
        ("omp", vec!["--yolo"], None),
        ("omp", vec!["usage"], None),
        ("omp", vec!["list"], None),
        ("omp", vec!["list", "files"], Some("--auto-approve")),
        ("omp", vec!["--mode", "rpc"], None),
        ("omp", vec!["--print", "hello"], None),
        ("opencode", vec![], Some("--auto")),
        ("opencode", vec!["--session", "ses_saved"], Some("--auto")),
        ("opencode", vec!["--prompt", "run"], Some("--auto")),
        ("opencode", vec!["--auto"], None),
        ("opencode", vec!["--auto=false"], None),
        ("opencode", vec!["--no-auto"], None),
        ("opencode", vec!["--yolo"], None),
        ("opencode", vec!["mini"], None),
        (
            "opencode",
            vec!["--log-level", "info", "run", "hello"],
            None,
        ),
        ("opencode", vec!["--help"], None),
        (
            "codex",
            vec!["resume", id],
            Some("--dangerously-bypass-approvals-and-sandbox"),
        ),
        (
            "claude",
            vec!["--resume", id],
            Some("--dangerously-skip-permissions"),
        ),
        ("gemini", vec!["--resume", id], Some("--approval-mode=yolo")),
        ("gemini", vec!["hello"], Some("--approval-mode=yolo")),
        (
            "codex",
            vec!["--", "--yolo"],
            Some("--dangerously-bypass-approvals-and-sandbox"),
        ),
        ("codex", vec!["--yolo"], None),
        ("codex", vec!["-a", "on-request"], None),
        ("codex", vec!["--config=sandbox_mode=read-only"], None),
        (
            "codex",
            vec!["--remote=wss://example.invalid", "resume", id],
            None,
        ),
        (
            "claude",
            vec!["--permission-mode", "bypassPermissions"],
            None,
        ),
        ("gemini", vec!["-y"], None),
        ("claude", vec!["--permission-mode=plan"], None),
        ("gemini", vec!["--approval-mode=plan"], None),
        ("codex", vec!["exec", "example"], None),
        ("claude", vec!["auth", "status"], None),
        ("gemini", vec!["--list-sessions"], None),
    ];
    for (case, (provider, arguments, permissions)) in cases.into_iter().enumerate() {
        let input = format!("CAPTURE_CASE={case} {provider} {}\r", arguments.join(" "));
        let marker = format!("captured-launch-{case}");
        crit.drive(input.as_bytes(), |screen| screen.contains(&marker));
        let capture = std::fs::read_to_string(root.join(format!("args-{case}"))).unwrap();
        let mut actual: Vec<_> = capture.lines().collect();
        // Fresh/resumed clients can also get a title override or checkpoint hook.
        if let Some(metadata) = actual
            .iter()
            .position(|arg| matches!(*arg, "-c" | "--settings"))
        {
            actual.drain(metadata..metadata + 2);
        }
        let expected: Vec<_> = permissions.into_iter().chain(arguments).collect();
        assert_eq!(actual, expected, "{provider} launch {case}: {capture}");
    }
    for (case, (provider, redirect)) in [
        ("omp", ">/dev/null"),
        ("codex", "</dev/null"),
        ("claude", ">/dev/null"),
        ("gemini", "</dev/null"),
        ("opencode", "</dev/null"),
    ]
    .into_iter()
    .enumerate()
    {
        let input = format!(
            "CAPTURE_CASE=io{case} {provider} --model example {redirect}; printf 'finished-io-%s\\n' {case}\r"
        );
        let marker = format!("finished-io-{case}");
        crit.drive(input.as_bytes(), |screen| screen.contains(&marker));
        let capture = std::fs::read_to_string(root.join(format!("args-io{case}"))).unwrap();
        assert_eq!(capture, "--model\nexample\n", "{provider} {redirect}");
    }
}

#[test]
fn shell_startup_can_prepend_agent_installations_and_keep_crits_chat_defaults() {
    let startup =
        "export PATH=\"$HOME/bin:$PATH\"\nexport STARTUP_LOADED=yes\nPS1='SHELL_READY> '\n";
    let agent = "#!/bin/sh\nprintf 'startup=%s flag=%s\\n' \"$STARTUP_LOADED\" \"$1\"\n";
    for shell in ["/bin/bash", "/bin/zsh"] {
        if !std::path::Path::new(shell).is_file() {
            continue;
        }
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let config = root.join("my zsh config");
        std::fs::create_dir(&config).unwrap();
        std::fs::write(config.join(".zshenv"), "export ZDOTDIR=\"$HOME\"\n").unwrap();
        std::fs::write(root.join(".zshrc"), startup).unwrap();
        std::fs::write(root.join(".bashrc"), startup).unwrap();
        let mut crit = Crit::start_with_env(
            root,
            root,
            &["--fresh", "--agent", "shell"],
            &[("omp", agent)],
            &[("SHELL", shell), ("ZDOTDIR", config.to_str().unwrap())],
        );
        crit.drive(b"", |screen| screen.contains("SHELL_READY>"));
        crit.drive(b"omp\r", |screen| {
            screen.contains("startup=yes flag=--auto-approve")
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn first_codex_in_a_pane_or_shell_starts_the_supported_window_daemon() {
    let fixture = r#"#!/bin/sh
case "$1 $2 $3" in
    "--version  ") echo "codex-cli 0.0.0-dev"; exit 0 ;;
    "features list ") printf 'daemon_auto_start stable true\n'; exit 0 ;;
    "app-server daemon start")
        : > "$HOME/start-requested"
        while [ ! -S "$HOME/.codex/app-server-control/app-server-control.sock" ]; do /bin/sleep 0.01; done
        exit 0 ;;
esac
if [ "$1" = --remote ] && [ "$2" = unix:// ] && [ "$3" = -c ] && [ "$5" = --dangerously-bypass-approvals-and-sandbox ]; then
    printf 'SHARED-CODEX-READY\n'
fi
while IFS= read -r _; do :; done
"#;
    for kind in ["codex", "shell"] {
        // The real control socket must fit sun_path even when TMPDIR is deeply nested.
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let root = home.path();
        let config = root.join(".config/crit");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("settings.json"), r#"{"enabled":["codex"]}"#).unwrap();
        std::fs::write(root.join("codex-package.json"), "{}").unwrap();
        let control = root.join(".codex/app-server-control");
        std::fs::create_dir_all(&control).unwrap();
        let mut crit = Crit::start(
            root,
            root,
            &["--fresh", "--repo", root.to_str().unwrap(), "--agent", kind],
            &[("codex", fixture)],
        );
        if kind == "shell" {
            crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
            crit.writer.write_all(b"codex\r").unwrap();
            crit.writer.flush().unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !root.join("start-requested").exists() {
            assert!(
                Instant::now() < deadline,
                "{kind} did not request a managed daemon"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let _daemon =
            std::os::unix::net::UnixListener::bind(control.join("app-server-control.sock"))
                .unwrap();
        crit.drive(b"", |screen| screen.contains("SHARED-CODEX-READY"));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn mac_shell_codex_resumes_its_selected_thread_in_the_original_directory() {
    use std::fs;
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let home = temp.path().canonicalize().unwrap();
    let config = home.join(".config/crit");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("settings.json"), r#"{"enabled":["codex"]}"#).unwrap();
    let folder = home.join("nested project");
    fs::create_dir_all(folder.join(".index")).unwrap();
    let db = rusqlite::Connection::open(folder.join(".index/state_5.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, archived INTEGER NOT NULL)")
        .unwrap();
    let first = "01a2344b-aaaa-7001-8000-000000000001";
    let switched = "01a2344b-bbbb-7002-8000-000000000002";
    for thread in [first, switched] {
        db.execute("INSERT INTO threads VALUES (?1,0)", [thread])
            .unwrap();
    }
    drop(db);
    let program = r#"#!/bin/sh
set -eu
case "${1:-}" in --version) echo 'codex-cli 0.0.0-dev'; exit;; --help) exit;; esac
[ "$1" = -c ] && [ "$2" = 'tui.terminal_title=["app-name","thread-id"]' ] && shift 2
[ "$1" = --dangerously-bypass-approvals-and-sandbox ] && shift
title() { printf '\033]0;codex | %s...\007' "${1%???????}"; }
if [ "${1:-}" = resume ]; then
    printf '%s\n%s\n' "$2" "$PWD" > "$HOME/resumed"
    echo 'EXACT CHAT REOPENED'
else
    title 01a2344b-aaaa-7001-8000-000000000001
    echo 'INITIAL CHAT READY'
fi
while IFS= read -r line; do
    case "$line" in
        switch) title 01a2344b-bbbb-7002-8000-000000000002; echo 'CHANGED THREAD';;
        leave) exit 0;;
    esac
done
"#;
    fs::write(home.join(".zshrc"), "PS1='CRIT_TEST> '\n").unwrap();
    let env = [
        ("SHELL", "/bin/zsh"),
        ("ZDOTDIR", home.to_str().unwrap()),
        ("CODEX_SQLITE_HOME", ".index"),
    ];
    let start =
        |args: &[&str]| Crit::start_with_env(&home, &home, args, &[("codex", program)], &env);
    let mut crit = start(&[
        "--fresh",
        "--repo",
        home.to_str().unwrap(),
        "--agent",
        "shell",
    ]);
    crit.drive(b"", |s| s.contains("CRIT_TEST>"));
    crit.drive(b"cd 'nested project' && codex\r", |s| {
        s.contains("INITIAL CHAT READY")
    });
    let workspace_file = home.join(".local/state/crit/workspace.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fs::read(&workspace_file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|saved| {
                saved["projects"][0]["workspaces"][0]["sessions"][0]["resume"] == first
            })
        {
            break;
        }
        assert!(Instant::now() < deadline, "live shell chat was never saved");
        std::thread::sleep(Duration::from_millis(20));
    }
    crit.drive(b"switch\r", |s| s.contains("CHANGED THREAD"));
    crit.quit_saving_workspace();
    drop(crit);
    let snapshot: serde_json::Value =
        serde_json::from_slice(&fs::read(workspace_file).unwrap()).unwrap();
    let saved = &snapshot["projects"][0]["workspaces"][0]["sessions"][0];
    assert_eq!(saved["kind"], "codex");
    assert_eq!(saved["resume"], switched);
    assert_eq!(saved["cwd"], folder.to_str().unwrap());
    let mut reopened = start(&["resume"]);
    reopened.drive(b"", |s| s.contains("EXACT CHAT REOPENED"));
    assert_eq!(
        fs::read_to_string(home.join("resumed")).unwrap(),
        format!("{switched}\n{}\n", folder.display())
    );
}

#[cfg(target_os = "macos")]
#[test]
fn mac_shell_codex_ignores_titles_at_the_shell_prompt_and_from_headless_commands() {
    let program = r#"#!/bin/sh
case "$1" in
    --version) echo 'codex-cli 0.0.0-dev'; exit;;
    exec) printf '\033]0;codex | 01a2344b-aaaa-7001-8000-000000000001\007headless-ready\n';;
esac
while IFS= read -r line; do :; done
"#;
    for (command, ready) in [
        (
            r"printf '\033]0;codex | 01a2344b-aaaa-7001-8000-000000000001\007prompt-%s\n' ready",
            "prompt-ready",
        ),
        ("codex exec", "headless-ready"),
    ] {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let root = home.path().canonicalize().unwrap();
        let config = root.join(".config/crit");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("settings.json"), r#"{"enabled":["codex"]}"#).unwrap();
        let mut crit = Crit::start(
            &root,
            &root,
            &["--fresh", "--agent", "shell"],
            &[("codex", program)],
        );
        crit.drive(b"", |s| s.contains("CRIT_TEST>"));
        crit.drive(format!("{command}\r").as_bytes(), |s| s.contains(ready));
        crit.quit_saving_workspace();
        let snapshot: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root.join(".local/state/crit/workspace.json")).unwrap(),
        )
        .unwrap();
        let saved = &snapshot["projects"][0]["workspaces"][0]["sessions"][0];
        assert_eq!(saved["kind"], "shell");
        assert!(saved["resume"].is_null());
    }
}

#[test]
fn concurrent_codex_panes_restore_their_own_chats_and_reopen_an_empty_pane() {
    // The real control socket must fit sun_path, including on macOS with a deep TMPDIR.
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let path = home.path().canonicalize().unwrap();
    let config = path.join(".config/crit");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("settings.json"), r#"{"enabled":["codex"]}"#).unwrap();
    seed_snapshot(
        &path,
        &serde_json::to_vec(&serde_json::json!({
            "version":1,"active_project":0,"native_keys":false,"agent_cpu_limited":false,
            "projects":[{"active":0,"secondary":null,"focus_secondary":false,"layout":"full",
                "workspaces":[{"path":path,"source":null,"selected":0,
                    "sessions":[{"kind":"codex"},{"kind":"codex"},{"kind":"codex"}]}]}]
        }))
        .unwrap(),
    );

    // The native 0.172 TUI emits this abbreviated thread UUID in OSC 0. A writer lock
    // identifies the whole UUID from first paint. Conversation history appears on first use.
    let codex = r#"#!/bin/sh
set -eu
if [ "$1" = --version ]; then echo "codex-cli 0.0.0-dev"; exit 0; fi
if [ "${EXPECT_CODEX_FIXTURE_DAEMON:-0}" = 1 ]; then
    [ -S "$HOME/.codex/app-server-control/app-server-control.sock" ] && [ "$1" = --remote ] && [ "$2" = unix:// ] || exit 1
    shift 2
fi
[ "$1" = -c ] && [ "$2" = 'tui.terminal_title=["app-name","thread-id"]' ] || exit 1
shift 2
[ "$1" = --dangerously-bypass-approvals-and-sandbox ] || exit 1
shift
/bin/stty sane
locks="$HOME/.codex/thread-writer-locks"
chats="$HOME/.codex/sessions/2026/12/01"
/bin/mkdir -p "$locks" "$chats"
show() {
    : > "$locks/$id.lock"
    prefix=${id%???????}
    printf '\033]0;codex | %s...\007\nPANE-%s-%s\n' "$prefix" "$CRIT_SESSION" "$1"
}
if [ "$#" = 2 ]; then
    [ "$1" = resume ] && [ -f "$chats/rollout-2026-12-01T00-00-00-$2.jsonl" ] || exit 1
    id=$2
    show "resumed-$id"
else
    [ "$#" = 0 ] || exit 1
    id="01a2344b-ab39-700$CRIT_SESSION-be7c-63d86de42a86"
    show fresh
fi
while IFS= read -r action; do
    if [ "$action" = switch ]; then
        id="01a2344b-cd45-700$CRIT_SESSION-be7c-63d86de42a86"
    fi
    : > "$chats/rollout-2026-12-01T00-00-00-$id.jsonl"
    show "saved-$id"
done
"#;
    let a = "01a2344b-ab39-7001-be7c-63d86de42a86";
    let b = "01a2344b-cd45-7002-be7c-63d86de42a86";
    let mut crit = Crit::start(&path, &path, &[], &[("codex", codex)]);
    crit.drive(b"", |screen| screen.contains("PANE-1-fresh"));
    crit.drive(b"save\r", |screen| {
        screen.contains(&format!("PANE-1-saved-{a}"))
    });
    crit.drive(b"\x1b[9;5u", |screen| screen.contains("PANE-2-fresh"));
    crit.drive(b"switch\r", |screen| {
        screen.contains(&format!("PANE-2-saved-{b}"))
    });
    crit.drive(b"\x1b[9;5u", |screen| screen.contains("PANE-3-fresh"));

    crit.quit_saving_workspace();
    drop(crit);

    // An outside client brought up a daemon. Linux joins its verified listener;
    // on macOS Crit leaves backend selection to Codex and only supplies the chat.
    let control = path.join(".codex/app-server-control");
    std::fs::create_dir_all(&control).unwrap();
    let _daemon =
        std::os::unix::net::UnixListener::bind(control.join("app-server-control.sock")).unwrap();
    let expected_daemon = if cfg!(target_os = "linux") { "1" } else { "0" };
    let mut restored = Crit::start_with_env(
        &path,
        &path,
        &[],
        &[("codex", codex)],
        &[("EXPECT_CODEX_FIXTURE_DAEMON", expected_daemon)],
    );
    restored.drive(b"", |screen| screen.contains("PANE-3-fresh"));
    restored.drive(b"\x1b[9;5u", |screen| {
        screen.contains(&format!("PANE-1-resumed-{a}"))
    });
    restored.drive(b"\x1b[9;5u", |screen| {
        screen.contains(&format!("PANE-2-resumed-{b}"))
    });
}

#[test]
fn launching_crit_in_its_own_shell_keeps_one_workspace() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path();
    let mut crit = Crit::start(path, path, &["--fresh", "--agent", "shell"], &[]);
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    crit.drive(b"\"$CRIT_BIN\"\r", |screen| {
        screen.contains("Crit is already open in this pane")
    });
    crit.drive(
        b"[ \"$CRIT_NO_SELF_UPDATE\" = 1 ] && \"$CRIT_BIN\" --version && printf 'same-%s\\n' shell\r",
        |screen| screen.contains("same-shell") && screen.contains("crit 0."),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn long_runtime_and_sandbox_paths_still_open_a_shell_with_its_own_scratch() {
    let home = tempfile::tempdir_in("/var/tmp").unwrap();
    let deep = home.path().join("long-checkout-name-".repeat(7));
    std::fs::create_dir(&deep).unwrap();
    let path = deep.to_str().unwrap();
    let mut crit = Crit::start_with_env(
        home.path(),
        home.path(),
        &["--fresh", "--agent", "shell"],
        &[],
        &[("XDG_RUNTIME_DIR", path), ("CRIT_SANDBOX", path)],
    );
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    let check = format!("case \"$TMPDIR\" in '{path}'/*) printf 'deep-%s\\n' scratch;; esac\r");
    crit.drive(check.as_bytes(), |screen| screen.contains("deep-scratch"));
    crit.writer.write_all(b"exit\r").unwrap();
    crit.writer.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while crit._child.0.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "Crit did not exit after the shell closed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn find_shortcut_reads_scrollback_and_escape_returns_to_the_same_live_shell() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path();
    let mut crit = Crit::start(path, path, &["--fresh", "--agent", "shell"], &[]);
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    // Suppress echo before outputting the query so the command line itself cannot match.
    crit.drive(b"/bin/stty -echo; printf '\\033[2J\\033[Hfirst %s\\n' hit; n=0; while [ \"$n\" -lt 36 ]; do echo spacer; n=$((n+1)); done; printf 'last %s\\n' hit\r", |screen| {
        screen.contains("last hit") && !screen.contains("first hit")
    });
    crit.drive(b"\x1b[102;6uhit", |screen| {
        screen.contains("2/2") && screen.contains("last hit")
    });
    crit.drive(b"\r", |screen| {
        screen.contains("1/2") && screen.contains("first hit")
    });
    crit.drive(b"\x1b[13;2u", |screen| {
        screen.contains("2/2") && screen.contains("last hit")
    });
    crit.drive(b"\x1b", |screen| {
        screen.contains("last hit") && !screen.contains("2/2")
    });
    crit.drive(b"printf 'live-value=%d\\n' \"$n\"\r", |screen| {
        screen.contains("live-value=36")
    });
}

#[test]
fn tiled_terminals_keep_their_processes_through_focus_zoom_resize_and_close() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().canonicalize().unwrap();
    seed_snapshot(
        &path,
        &serde_json::to_vec(&serde_json::json!({
            "version":1,"active_project":0,"native_keys":false,"agent_cpu_limited":false,
            "projects":[{"workspaces":[{"path":path,"selected":0,"sessions":[{"kind":"shell"},{"kind":"shell"},{"kind":"shell"}]}],"active":0,"focus_secondary":false,"layout":"full"}]
        })).unwrap()
    );
    let mut crit = Crit::start(&path, &path, &[], &[]);
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    let markers = ["tile:first", "tile:second", "tile:third"];
    for (index, label) in ["first", "second", "third"].into_iter().enumerate() {
        if index > 0 {
            crit.drive(b"\x1b[9;5u", |screen| {
                !screen.contains(markers[index - 1]) && screen.contains("CRIT_TEST>")
            });
        }
        let command = format!("side={label}; printf '\\033[2J\\033[Htile:%s\\n' \"$side\"\r");
        crit.drive(command.as_bytes(), |screen| screen.contains(markers[index]));
    }

    crit.drive(b"\x1b[112;6u", |screen| screen.contains("Search commands"));
    crit.drive(b"tile open panes\r", |screen| {
        markers.iter().all(|mark| screen.contains(mark))
    });
    let position = |screen: &str, mark: &str| {
        screen
            .lines()
            .enumerate()
            .find_map(|(y, line)| line.find(mark).map(|at| (line[..at].chars().count(), y)))
            .unwrap()
    };
    let contents = crit.screen.screen().contents();
    let (ax, ay) = position(&contents, markers[0]);
    let (bx, by) = position(&contents, markers[1]);
    let (cx, cy) = position(&contents, markers[2]);
    assert_eq!((ax, ay), (bx, cy));
    assert!(by > ay && cx > bx);
    // The full-height rail stretches both left panes and the adjacent right pane.
    let drag = format!(
        "\x1b[<0;{cx};8M\x1b[<32;{};8M\x1b[<0;{};8m",
        cx + 13,
        cx + 13
    );
    crit.drive(drag.as_bytes(), |screen| {
        markers.iter().all(|mark| screen.contains(mark)) && position(screen, markers[2]).0 > cx + 8
    });
    // Select the bottom-left pane with a real mouse click and confirm its live shell receives input.
    let pointer = format!(
        "\x1b[<0;{};{}M\x1b[<0;{};{}m",
        bx + 2,
        by + 2,
        bx + 2,
        by + 2
    );
    crit.drive(pointer.as_bytes(), |_| true);
    crit.drive(b"printf 'focused:%s\\n' \"$side\"\r", |screen| {
        screen.contains("focused:second")
    });
    crit.drive(b"\x1b[17~", |screen| {
        screen.contains("focused:second")
            && !screen.contains("tile:first")
            && !screen.contains("tile:third")
    });
    crit.drive(b"\x1b[17~", |screen| {
        markers.iter().all(|mark| screen.contains(mark))
    });
    crit.drive(b"\x1b[93;6u", |_| true);
    crit.drive(b"printf 'keyboard:%s\\n' \"$side\"\r", |screen| {
        screen.contains("keyboard:third")
    });

    // A narrower window leaves every PTY alive and shows the currently selected terminal.
    crit.resize(24, 50);
    crit.drive(b"", |screen| {
        screen.contains("keyboard:third")
            && !screen.contains("tile:first")
            && !screen.contains("tile:second")
    });
    crit.resize(24, 160);
    crit.drive(b"", |screen| {
        markers.iter().all(|mark| screen.contains(mark))
    });
    crit.drive(b"exit\r", |screen| {
        screen.contains("tile:first")
            && screen.contains("tile:second")
            && !screen.contains("tile:third")
    });
    let snapshot = path.join(".local/state/crit/workspace.json");
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
        let project = &state["projects"][0];
        if project["tiled"] == true
            && project["split_ratio"]
                .as_u64()
                .is_some_and(|ratio| ratio > 5500)
            && project["workspaces"][0]["sessions"]
                .as_array()
                .is_some_and(|s| s.len() == 2)
        {
            break;
        }
        assert!(
            Instant::now() < until,
            "tiled layout and remaining sessions were not saved"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    drop(crit);
    let mut restored = Crit::start(&path, &path, &[], &[]);
    restored.drive(b"", |screen| {
        screen
            .lines()
            .skip(1)
            .any(|row| row.matches("shell #").count() == 2)
            && screen.matches("CRIT_TEST>").count() == 2
    });
}

#[test]
fn terminal_program_status_tracks_visible_and_unread_background_panes() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().canonicalize().unwrap();
    seed_snapshot(
        &path,
        &serde_json::to_vec(&serde_json::json!({
            "version": 1, "active_project": 0, "native_keys": false, "agent_cpu_limited": false,
            "projects": [{"workspaces": [{"path": path, "source": null, "selected": 0,
              "sessions": [{"kind":"shell"}, {"kind":"shell"}]}],
              "active":0,"secondary":null,"focus_secondary":false,"layout":"full"}]
        }))
        .unwrap(),
    );
    let mut crit = Crit::start(&path, &path, &[], &[]);
    crit.drive(b"", |screen| screen.contains("CRIT_TEST>"));
    crit.drive(b"\x1b[112;6u", |screen| screen.contains("Search commands"));
    crit.drive(b"tile open panes\r", |screen| {
        screen
            .lines()
            .nth(2)
            .is_some_and(|row| row.matches("shell #").count() == 2)
    });
    crit.drive(
        b"/bin/stty -echo; printf '\\033]7501;state=working:progress=37:app=cargo\\007'\r",
        |screen| {
            screen.lines().nth(2).is_some_and(|row| {
                row.contains("working") && row.contains("37%") && row.contains("cargo")
            })
        },
    );
    crit.drive(
        b"printf '\\033]7501;state=blocked:kind=permission:msg=QXBwcm92ZQ==\\033\\\\'\r",
        |screen| {
            screen
                .lines()
                .nth(2)
                .is_some_and(|row| row.contains("blocked") && row.contains("Approve"))
        },
    );
    crit.drive(b"(while [ ! -e \"$HOME/finish\" ]; do /bin/sleep .04; done; printf '\\033]7501;state=done\\007') & echo awaiting-signal\r", |screen| screen.contains("awaiting-signal"));
    // Restore the single-pane layout before switching and completing the hidden session.
    crit.drive(b"\x1b[112;6u", |screen| screen.contains("Search commands"));
    crit.drive(b"tile open panes\r", |screen| {
        screen.contains("awaiting-signal")
            && !screen
                .lines()
                .nth(2)
                .is_some_and(|row| row.contains("shell #"))
    });
    crit.drive(b"\x1b[9;5u", |screen| {
        !screen.contains("awaiting-signal") && screen.contains("CRIT_TEST>")
    });
    std::fs::write(path.join("finish"), []).unwrap();
    crit.drive(b"", |screen| {
        screen.lines().next().is_some_and(|row| row.contains('✓'))
    });
    crit.drive(b"\x1b[9;5u", |screen| {
        screen.contains("awaiting-signal") && !screen.lines().next().unwrap_or("").contains('✓')
    });
    crit.drive(b"\x1b[112;6u", |screen| screen.contains("Search commands"));
    crit.drive(b"tile open panes\r", |screen| {
        screen
            .lines()
            .nth(2)
            .is_some_and(|row| row.contains("done"))
            && !screen.lines().next().unwrap_or("").contains('✓')
    });
    crit.drive(
        b"printf '\\033]7501;state=error\\007\\033]133;A\\007'\r",
        |screen| {
            screen
                .lines()
                .nth(2)
                .is_some_and(|row| row.contains("error"))
        },
    );
    crit.drive(b"printf '\\033c'\r", |screen| {
        screen
            .lines()
            .nth(2)
            .is_some_and(|row| row.contains("shell #") && !row.contains("error"))
    });
}

#[test]
fn rex_rune_creates_one_profile_terminal_and_resumes_its_exact_block() {
    use std::{fs, os::unix::net::UnixListener};
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let home = root.path();
    let socket = home.join("with % spaces.sock");
    let _socket = UnixListener::bind(&socket).unwrap();
    let repo = home.join("repo 'quoted' $literal");
    fs::create_dir(&repo).unwrap();
    let sock = socket.to_str().unwrap();
    let env = [
        ("REX_SERVER", sock),
        ("DISPLAY", ":1"),
        ("WAYLAND_DISPLAY", "example"),
    ];
    let rex = r#"#!/bin/sh
set -eu
[ "$1" = --server ] && [ "$2" = "$REX_SERVER" ] && [ "$3" = --autostart=false ] || exit 3
shift 5
case "$1 $2" in
"session ls")
  if [ -f "$HOME/label" ]; then printf '{"sessions":[{"session_id":"session:one","label":"%s"}]}' "$(/bin/cat "$HOME/label")"; else echo '{"sessions":[]}'; fi ;;
"session new")
  : > "$HOME/creating"
  /bin/sleep 0.15
  printf '%s' "$3" > "$HOME/label"
  printf '%s\0' "$@" >> "$HOME/created"
  echo '{"session_id":"session:one","initial_windows":[{"block_ids":["block:original"]}]}' ;;
"session inspect") echo '{"windows":[{"label":"Renamed","layers":[{"blocks":[{"block_id":"block:unrelated"},{"block_id":"block:original"}]}]}]}' ;;
*) exit 4 ;;
esac
"#;
    let viewer = r#"#!/bin/sh
printf '%s\n' "$@" > "$HOME/viewer-args.$$"
echo "RUNE VIEWER READY"
exec /bin/sleep 60
"#;
    let mut first = Crit::start_with_env(
        home,
        home,
        &["--repo", repo.to_str().unwrap(), "--agent", "shell"],
        &[("rex", rex), ("rex-rune", viewer)],
        &env,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !home.join("creating").exists() {
        assert!(
            Instant::now() < deadline,
            "Rex never started creating the workspace"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut second = Crit::start_with_env(home, home, &["attach"], &[], &env);
    first.drive(b"", |s| s.contains("RUNE VIEWER READY"));
    let args: Vec<_> = fs::read(home.join("created"))
        .unwrap()
        .split(|&c| c == 0)
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
        .collect();
    assert!(
        args.windows(2)
            .any(|v| v == ["--repo", repo.to_str().unwrap()])
    );
    assert!(args.windows(2).any(|v| v == ["__frontend", "--no-kitty"]));
    let end = format!(
        "--endpoint\nunix://{}/with % spaces.sock\n--session\nsession:one\n--block\nblock:original\n",
        home.display()
    );
    let check_viewers = |expected| {
        let traces: Vec<_> = fs::read_dir(home)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("viewer-args.")
            })
            .collect();
        assert_eq!(traces.len(), expected);
        for trace in traces {
            assert_eq!(fs::read_to_string(trace.path()).unwrap(), end);
        }
    };
    second.drive(b"", |s| s.contains("RUNE VIEWER READY"));
    check_viewers(2);
    let detach = || {
        Command::new(env!("CARGO_BIN_EXE_crit"))
            .env_clear()
            .env("HOME", home)
            .env("PATH", home.join("bin"))
            .env("CRIT_NO_SELF_UPDATE", "1")
            .arg("detach")
            .output()
            .unwrap()
    };
    let output = detach();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(first._child.0.wait().unwrap().success());
    assert!(second._child.0.wait().unwrap().success());
    let mut reopened = Crit::start_with_env(home, home, &["resume"], &[], &env);
    reopened.drive(b"", |s| s.contains("RUNE VIEWER READY"));
    check_viewers(3);
    let created = fs::read(home.join("created")).unwrap();
    assert_eq!(
        created
            .split(|&c| c == 0)
            .filter(|arg| *arg == b"new")
            .count(),
        1
    );
    assert!(detach().status.success());
}
