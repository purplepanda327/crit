use super::*;
use serde_json::Value;
use std::{ffi::OsStr, process::Command};

mod legacy;

fn executable(path: &Path) -> Reporter {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::copy("/bin/sh", path).unwrap();
    Reporter::new(path.to_owned(), &fs::metadata(path).unwrap())
}

fn command(definition: &[u8]) -> String {
    let doc: Value = serde_json::from_slice(definition).unwrap();
    assert_eq!(doc["hooks"]["SessionEnd"][0]["matcher"], "exit");
    doc["hooks"]["AfterAgent"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn old_profiles_keep_both_historical_hook_formats_across_updates() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let baseline = executable(&root.join("installed '$HOME/crit\n"));
    let first = executable(&root.join("cache/build-one/crit"));
    let second = executable(&root.join("cache/build-two/crit"));
    for (oldest, digest) in [
        (
            false,
            "2ca880220cd3af01460d8a988e33ac6b0c2dc1a685fb81814d53bb6861029164",
        ),
        (
            true,
            "aa15e5ea45293a3751c137a235ecb9a8bb797af63f300a698cc7415cae90e3e3",
        ),
    ] {
        let golden = legacy::hook_definition(Path::new("/installed/crit"), oldest).unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(&golden)), digest);
        let profile = tempfile::tempdir_in(&root).unwrap();
        let old = profile.path().join("crit-session");
        let old_file = old.join("hooks/hooks.json");
        let expected = legacy::hook_definition(&baseline.executable, oldest).unwrap();
        fs::create_dir_all(old.join("hooks")).unwrap();
        fs::write(old.join("gemini-extension.json"), legacy::MANIFEST).unwrap();
        fs::write(&old_file, &expected).unwrap();
        let old_inode = fs::metadata(&old_file).unwrap().ino();
        let extensions = profile.path();
        std::thread::scope(|scope| {
            for version in [&baseline, &first, &second] {
                scope.spawn(move || install_in(extensions, version).unwrap());
            }
        });
        let directory = extensions.join(NAME).join("hooks");
        let hook_file = directory.join("hooks.json");
        let inode = fs::metadata(&hook_file).unwrap().ino();
        for version in [&baseline, &first, &second] {
            install_in(extensions, version).unwrap();
            let pin = directory.join(format!(".crit-reporter-{}", version.key));
            assert_eq!(fs::read_link(pin).unwrap(), version.executable);
        }
        assert_eq!(fs::metadata(hook_file).unwrap().ino(), inode);
        assert_eq!(fs::read(&old_file).unwrap(), expected);
        assert_eq!(fs::metadata(old_file).unwrap().ino(), old_inode);
        assert_eq!(
            fs::read(old.join("gemini-extension.json")).unwrap(),
            legacy::MANIFEST.as_bytes()
        );
    }
}

#[test]
fn foreign_extensions_and_links_are_preserved() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let version = executable(&root.join("bin/crit"));
    let old = root.join("crit-session");
    fs::write(&old, b"independent legacy occupant").unwrap();
    let destination = root.join(NAME);
    fs::create_dir(&destination).unwrap();
    assert!(install_in(&root, &version).is_err());
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
    fs::remove_dir(&destination).unwrap();
    install_in(&root, &version).unwrap();
    assert_eq!(fs::read(old).unwrap(), b"independent legacy occupant");
    let directory = destination.join("hooks");
    let path = directory.join("hooks.json");
    let owned = fs::read(&path).unwrap();
    let manifest = destination.join("gemini-extension.json");
    fs::write(&manifest, b"some other extension").unwrap();
    assert!(install_in(&root, &version).is_err());
    assert_eq!(fs::read(&manifest).unwrap(), b"some other extension");
    fs::write(&manifest, MANIFEST).unwrap();
    let mut edited: Value = serde_json::from_slice(&owned).unwrap();
    edited["hooks"]["AfterAgent"][0]["hooks"][0]["command"] = "another program".into();
    let edited = edited.to_string();
    fs::write(&path, &edited).unwrap();
    assert!(install_in(&root, &version).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    let outside = root.join("outside");
    fs::write(&outside, &owned).unwrap();
    fs::remove_file(&path).unwrap();
    symlink(&outside, &path).unwrap();
    assert!(install_in(&root, &version).is_err());
    assert_eq!(fs::read(&outside).unwrap(), owned);
    fs::remove_file(&path).unwrap();
    fs::write(&path, &owned).unwrap();
    let pin = directory.join(format!(".crit-reporter-{}", version.key));
    fs::remove_file(&pin).unwrap();
    fs::write(&pin, b"user file").unwrap();
    assert!(install_in(&root, &version).is_err());
    assert_eq!(fs::read(pin).unwrap(), b"user file");
}

#[test]
fn pinned_directory_round_trips_raw_unix_paths_through_sh() {
    let path = Path::new(OsStr::from_bytes(
        b"/a/'$(printf bad) \x60echo bad\x60/\\\xff\tend\n",
    ));
    let cmd = command(&hook_definition(path));
    let assignment = cmd
        .lines()
        .find(|line| line.starts_with("    pins="))
        .unwrap();
    let output = Command::new("/bin/sh")
        .args(["-c", &format!("{assignment}\nprintf %s \"$pins\"")])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, path.as_os_str().as_bytes());
}

#[cfg(target_os = "linux")]
#[test]
fn old_window_fixture() {
    use std::io::{self, Write};
    let Some(root) = std::env::var_os("CRIT_TEST_OLD_GEMINI_WINDOW") else {
        return;
    };
    let root = PathBuf::from(root);
    let extensions = root.join("extensions");
    legacy::install_in(&extensions).unwrap();
    println!("old window ready");
    io::stdout().flush().unwrap();
    io::stdin().read_exact(&mut [0]).unwrap();
    // This is the pre-updater installer, still running from its unlinked inode.
    legacy::install_in(&extensions).unwrap();
    for (name, reports) in [("crit-session", true), (NAME, false)] {
        let hook = fs::read(extensions.join(name).join("hooks/hooks.json")).unwrap();
        let output = Command::new("/bin/sh")
            .args(["-c", &command(&hook)])
            .env("CRIT_SOCKET", root.join("socket"))
            .env(
                "CRIT_GEMINI_REPORTER",
                format!("/proc/{}/exe", std::process::id()),
            )
            // An old window may have inherited these from a newer outer shell.
            .env(
                "CRIT_GEMINI_REPORTER_V2",
                format!("/proc/{}/exe", std::process::id()),
            )
            .env("CRIT_GEMINI_REPORTER_KEY", "0-0-a")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if reports {
            // Executing the running test image with "__chat-hook" runs zero Rust tests.
            assert!(String::from_utf8_lossy(&output.stdout).contains("running 0 tests"));
        } else {
            assert_eq!(output.stdout, b"{}\n");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_running_pre_updater_can_open_gemini_after_its_launcher_is_replaced() {
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        process::Stdio,
    };
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path().canonicalize().unwrap();
    let extensions = root.join("extensions");
    let public = root.join("installed crit's\n");
    fs::copy(std::env::current_exe().unwrap(), &public).unwrap();
    let _listener = UnixListener::bind(root.join("socket")).unwrap();
    let mut old = Command::new(&public)
        .args([
            "--exact",
            "gemini_chat::hooks::tests::old_window_fixture",
            "--nocapture",
        ])
        .env("CRIT_TEST_OLD_GEMINI_WINDOW", &root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(old.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(
            reader.read_line(&mut line).unwrap(),
            0,
            "old installer exited"
        );
        if line.contains("old window ready") {
            break;
        }
    }
    let old_hook = extensions.join("crit-session/hooks/hooks.json");
    assert_eq!(
        fs::read(&old_hook).unwrap(),
        legacy::hook_definition(&public, false).unwrap()
    );
    // The legacy installer also knows how to upgrade its earliest payload on
    // the next launch. A new Crit must leave that choice to the older window.
    let earliest = legacy::hook_definition(&public, true).unwrap();
    fs::write(&old_hook, &earliest).unwrap();
    let replacement = root.join("replacement");
    fs::copy("/bin/sh", &replacement).unwrap();
    fs::rename(replacement, &public).unwrap();
    let current = Reporter::new(public.clone(), &fs::metadata(&public).unwrap());
    install_in(&extensions, &current).unwrap();
    install_in(&extensions, &executable(&root.join("cache/build-two/crit"))).unwrap();
    assert_eq!(fs::read(&old_hook).unwrap(), earliest);
    old.stdin.take().unwrap().write_all(b"x").unwrap();
    let mut remaining = String::new();
    reader.read_to_string(&mut remaining).unwrap();
    assert!(old.wait().unwrap().success(), "{remaining}");
    assert_eq!(
        fs::read(old_hook).unwrap(),
        legacy::hook_definition(&public, false).unwrap()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn each_cached_window_uses_only_its_registered_reporter() {
    use std::os::unix::net::UnixListener;
    use std::process::Stdio;
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path().canonicalize().unwrap();
    let extensions = root.join("gem'ini/extensions");
    let public = executable(&root.join("public/crit\n"));
    let first = executable(&root.join("cache/build-one/crit"));
    let second = executable(&root.join("cache/build-two/crit (deleted)"));
    let foreign = executable(&root.join("unregistered/crit"));
    for version in [&public, &first, &second] {
        install_in(&extensions, version).unwrap();
    }
    let legacy = command(&legacy::hook_definition(&public.executable, false).unwrap());
    let stable = command(&fs::read(extensions.join(NAME).join("hooks/hooks.json")).unwrap());
    let socket = root.join("socket");
    let _listener = UnixListener::bind(&socket).unwrap();
    fs::write(root.join("__chat-hook"), "printf '%s' reported").unwrap();
    let report = |window: &Reporter, key: &str, unlink: bool| {
        let output = Command::new(&window.executable)
            .args([
                "-c",
                r#"
                export CRIT_GEMINI_REPORTER=
                export CRIT_GEMINI_REPORTER_V2=/proc/$$/exe
                if [ "$3" = unlink ]; then /bin/rm -- "$4"; fi
                /bin/sh -c "$1"
                /bin/sh -c "$2"
                exit $?
            "#,
                "window",
                &legacy,
                &stable,
                if unlink { "unlink" } else { "keep" },
            ])
            .arg(&window.executable)
            .current_dir(&root)
            .env("CRIT_SOCKET", &socket)
            .env("CRIT_GEMINI_REPORTER_KEY", key)
            .env("PATH", "/workspace-controlled")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    for version in [&public, &first, &second] {
        assert_eq!(report(version, &version.key, false), b"{}\nreported");
    }
    assert_eq!(report(&foreign, &public.key, false), b"{}\n{}\n");
    assert_eq!(report(&foreign, &foreign.key, false), b"{}\n{}\n");
    assert_eq!(report(&first, "../outside", false), b"{}\n{}\n");
    let mut sibling = Command::new(&first.executable)
        .args(["-c", "read hold"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let output = Command::new("/bin/sh")
        .args(["-c", &stable])
        .current_dir(&root)
        .env("CRIT_SOCKET", &socket)
        .env("CRIT_GEMINI_REPORTER", "")
        .env(
            "CRIT_GEMINI_REPORTER_V2",
            format!("/proc/{}/exe", sibling.id()),
        )
        .env("CRIT_GEMINI_REPORTER_KEY", &first.key)
        .output()
        .unwrap();
    drop(sibling.stdin.take());
    sibling.wait().unwrap();
    assert_eq!(output.stdout, b"{}\n");
    // A replacement at the registered public pathname is also ineligible until
    // an actual window running from its inode registers it.
    let replaced = executable(&root.join("another public/crit"));
    install_in(&extensions, &replaced).unwrap();
    let replacement = executable(&root.join("replacement"));
    fs::rename(replacement.executable, &replaced.executable).unwrap();
    assert_eq!(report(&replaced, &replaced.key, false), b"{}\n{}\n");
    assert_eq!(report(&public, &public.key, true), b"{}\nreported");
    assert_eq!(report(&second, &second.key, true), b"{}\nreported");
}
