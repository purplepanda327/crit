use super::*;
use serde_json::json;
use std::os::unix::ffi::OsStringExt;
use std::sync::{Barrier, atomic::AtomicUsize};

fn release(build: u64) -> Release {
    Release::new(build, &format!("{build:040x}")).unwrap()
}

fn asset(data: &[u8]) -> Asset {
    Asset {
        size: data.len() as u64,
        sha256: format!("{:x}", Sha256::digest(data)),
    }
}

fn publish(cache: &Path, build: u64, data: &[u8]) -> PathBuf {
    let release = release(build);
    install(cache, 0, &release, &asset(data), || Ok(data)).unwrap();
    cache.join(release.dirname())
}

#[test]
fn only_a_bounded_platform_manifest_can_select_an_asset() {
    let platform = "crit-linux-x86_64";
    let digest = asset(b"verified binary");
    let canonical = format!("build-{}", release(13).commit);
    let good = json!({"version":1,"build":13,"commit":release(13).commit,"tag":canonical,
        "assets":{(platform):{"size":digest.size,"sha256":digest.sha256}}});
    let parse = |value: &serde_json::Value| manifest(value.to_string().as_bytes(), platform);
    let download = parse(&good).unwrap();
    assert_eq!(download.release, release(13));
    assert_eq!(
        download.url,
        format!("{PROJECT}/download/{canonical}/{platform}")
    );
    let mut replay = good.clone();
    replay["build"] = json!(17);
    replay["tag"] = json!(format!("{canonical}-17"));
    let download = parse(&replay).unwrap();
    assert_eq!(
        download.release,
        Release::new(17, &release(13).commit).unwrap()
    );
    assert_eq!(
        download.url,
        format!("{PROJECT}/download/{canonical}-17/{platform}")
    );
    assert!(manifest(good.to_string().as_bytes(), "crit-macos-arm64").is_err());
    for (path, value) in [
        ("/version", json!(2)),
        ("/commit", json!("../other/release")),
        ("/commit", json!("A".repeat(40))),
        ("/build", json!(0)),
        ("/build", json!(-1)),
        ("/tag", json!("https://example.org/asset")),
        ("/tag", json!(format!("{canonical}/../other"))),
        ("/tag", json!(format!("{canonical}-14"))),
        ("/tag", json!(format!("{canonical}-013"))),
        ("/tag", json!(format!("build-{}", release(12).commit))),
        ("/assets/crit-linux-x86_64/size", json!(0)),
        ("/assets/crit-linux-x86_64/size", json!(ASSET_LIMIT + 1)),
        ("/assets/crit-linux-x86_64/sha256", json!("A".repeat(64))),
    ] {
        let mut invalid = good.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        assert!(parse(&invalid).is_err(), "{path}");
    }
    let mut missing = good.clone();
    missing.as_object_mut().unwrap().remove("tag");
    assert!(parse(&missing).is_err());
    let mut padded = good.to_string().into_bytes();
    padded.resize(MANIFEST_LIMIT as usize + 1, b' ');
    assert!(manifest(padded.as_slice(), platform).is_err());
    assert!(Release::from_dir(OsStr::new(&format!("build-001-{}", release(1).commit))).is_none());
}

#[test]
fn a_failed_download_never_replaces_working_bytes_or_leaves_executable_prefixes() {
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path();
    let good = publish(cache, 1, b"first build");
    let source = b"complete second build";
    let expected = asset(source);
    for bad in [
        &source[..8],
        b"complete second buile",
        b"complete second build trailing",
    ] {
        assert!(install(cache, 0, &release(2), &expected, || Ok(bad)).is_err());
        assert!(verified(&good).is_ok());
        assert_eq!(fs::read_dir(cache).unwrap().count(), 1);
    }
    let offline =
        || -> Result<&[u8]> { Err(io::Error::new(io::ErrorKind::NotConnected, "offline").into()) };
    assert!(install(cache, 0, &release(2), &expected, offline).is_err());
    assert!(verified(&good).is_ok());
    assert_eq!(generations(cache).unwrap(), vec![release(1)]);
}

#[test]
fn cached_data_is_verified_offline_and_a_corrupt_generation_can_be_repaired() {
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path();
    let dir = publish(cache, 1, b"expected");
    let path = dir.join("crit");
    fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
    fs::write(&path, b"tampered").unwrap();
    assert!(verified(&dir).is_err());
    publish(cache, 1, b"expected");
    assert!(verified(&dir).is_ok());
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o500);

    fs::remove_file(&path).unwrap();
    let elsewhere = cache.join("unrelated");
    fs::write(&elsewhere, b"expected").unwrap();
    std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
    assert!(verified(&dir).is_err());
    assert!(remove_generation(&dir).is_err());
    assert_eq!(fs::read(&elsewhere).unwrap(), b"expected");
}

#[test]
fn each_concurrent_download_is_published_once_and_older_builds_cannot_downgrade_it() {
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path();
    let both = Barrier::new(2);
    let downloads = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                both.wait();
                install(cache, 0, &release(3), &asset(b"three"), || {
                    downloads.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(50));
                    Ok(b"three".as_slice())
                })
                .unwrap();
            });
        }
    });
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    let skip = || -> Result<&[u8]> { panic!("current or newer release already available") };
    for (running, published) in [(0, 3), (0, 2), (4, 4), (10, 6)] {
        install(cache, running, &release(published), &asset(b"other"), skip).unwrap();
    }
    assert_eq!(generations(cache).unwrap(), vec![release(3)]);
}

#[test]
fn old_windows_keep_their_executable_and_its_helpers() {
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path();
    let stable = publish(cache, 1, b"one");
    let old = publish(cache, 2, b"two");
    let deferred_frontend = frontend_directory(cache, &generations(cache).unwrap())
        .unwrap()
        .join("crit");
    let window = verified(&old).unwrap();
    publish(cache, 3, b"three");
    publish(cache, 4, b"four");
    assert_eq!(fs::read(old.join("crit")).unwrap(), b"two");
    assert!(verified(&old).is_ok());
    drop(window);
    publish(cache, 5, b"five");
    assert_eq!(
        generations(cache).unwrap(),
        vec![release(5), release(4), release(1)]
    );
    assert_eq!(deferred_frontend, stable.join("crit"));
    assert_eq!(fs::read(deferred_frontend).unwrap(), b"one");
}

#[test]
fn replay_of_the_same_commit_advances_only_with_a_higher_build() {
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path();
    let first = release(8);
    let replay = Release::new(9, &first.commit).unwrap();
    install(cache, 0, &first, &asset(b"first"), || {
        Ok(b"first".as_slice())
    })
    .unwrap();
    install(cache, 8, &replay, &asset(b"replay"), || {
        Ok(b"replay".as_slice())
    })
    .unwrap();
    let skip = || -> Result<&[u8]> { panic!("would install an equal or older publication") };
    for release in [&first, &replay] {
        install(cache, 0, release, &asset(b"file"), skip).unwrap();
    }
    assert_eq!(generations(cache).unwrap(), vec![replay, first]);
}

#[test]
fn insecure_directory_or_metadata_disables_selection() {
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path();
    let dir = publish(cache, 1, b"binary");
    fs::set_permissions(dir.join("asset.json"), Permissions::from_mode(0o666)).unwrap();
    assert!(verified(&dir).is_err());
    fs::set_permissions(&dir, Permissions::from_mode(0o777)).unwrap();
    assert!(owned_directory(&dir, false).is_err());
    assert!(trusted_base(&dir, false).is_err());
}

#[test]
fn preserves_argv_zero_and_non_utf8_arguments() {
    let name = OsString::from_vec(b"crit alias \xff".to_vec());
    let arg = OsString::from_vec(b"repo with spaces \xfe".to_vec());
    let out = command(
        Path::new("/bin/sh"),
        [
            name.clone(),
            "-c".into(),
            r#"printf '%s\n%s' "$0" "$1""#.into(),
            name.clone(),
            arg.clone(),
        ]
        .into_iter(),
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    let mut expected = name.as_bytes().to_vec();
    expected.push(b'\n');
    expected.extend_from_slice(arg.as_bytes());
    assert_eq!(out.stdout, expected);
    // Without an explicit command-name after the script, sh uses its actual argv[0].
    let out = command(
        Path::new("/bin/sh"),
        [name.clone(), "-c".into(), r#"printf %s "$0""#.into()].into_iter(),
    )
    .output()
    .unwrap();
    assert_eq!(out.stdout, name.as_bytes());
}

#[test]
fn actual_offline_dispatch_selects_the_newest_good_cached_program() {
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path();
    publish(
        cache,
        3,
        b"#!/bin/sh\nprintf '%s\\n' \"$CRIT_RELEASE_CHECKED_PID\" \"$$\" \"$@\"\nexit 73\n",
    );
    let bad = publish(cache, 4, b"#!/bin/sh\nexit 91\n");
    fs::set_permissions(bad.join("crit"), Permissions::from_mode(0o700)).unwrap();
    fs::write(bad.join("crit"), b"#!/bin/sh\nexit 92\n").unwrap();
    let args = [
        "--exact",
        "self_update::tests::dispatch_fixture",
        "--nocapture",
    ];
    let child = Command::new(env::current_exe().unwrap())
        .args(args)
        .env("CRIT_TEST_DISPATCH_CACHE", cache)
        .env_remove(CHECKED_PID)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id().to_string();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(73));
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains(&format!("{pid}\n{pid}\n{}\n", args.join("\n")))
    );
    assert!(!enabled());
}

#[test]
fn dispatch_fixture() {
    if let Some(cache) = env::var_os("CRIT_TEST_DISPATCH_CACHE") {
        dispatch(Path::new(&cache), 0, true, launch_args).unwrap();
        panic!("verified fixture did not exec");
    }
}

#[test]
fn a_check_that_fails_is_repeated_soon_and_then_less_often() {
    let minutes = |failures| next_check(failures).as_secs_f64() / 60.0;
    assert_eq!(minutes(0), 15.0);
    assert_eq!([1, 2, 3, 4].map(minutes), [0.25, 0.5, 1.0, 2.0]);
    assert_eq!([7, 8, u32::MAX].map(minutes), [15.0; 3]);
}

#[test]
fn only_a_verified_build_is_announced() {
    let cache = tempfile::tempdir().unwrap();
    assert_eq!(newest(cache.path()), None);
    publish(cache.path(), 12, b"twelve");
    let broken = publish(cache.path(), 13, b"thirteen");
    assert_eq!(newest(cache.path()), Some(13));
    fs::set_permissions(broken.join("crit"), Permissions::from_mode(0o700)).unwrap();
    fs::write(broken.join("crit"), b"tampered").unwrap();
    assert_eq!(newest(cache.path()), Some(12));
}
