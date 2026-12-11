use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

const CRIT: &str = env!("CARGO_BIN_EXE_crit");

struct Fixture {
    temp: tempfile::TempDir,
    path: String,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let ssh = bin.join("ssh");
        // Preserve the production noninteractive remote command and an empty remote PATH.
        fs::write(
            &ssh,
            r#"#!/bin/sh
while [ "$#" -gt 2 ]; do
    case "$1" in -T) shift ;; -o) shift 2 ;; *) exit 91 ;; esac
done
[ "$#" = 2 ] || exit 92
export HOME="$FIXTURES/$1" PATH=/usr/bin:/bin
unset XDG_CONFIG_HOME XDG_STATE_HOME
if [ "${2##* }" = serve ] && { [ -e "$HOME/break-serve" ] || [ -e "$FIXTURES/break-serve-$1" ]; }; then exit 93; fi
exec /bin/sh -c "$2"
"#,
        )
        .unwrap();
        fs::set_permissions(ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", bin.display());
        Self { temp, path }
    }
    fn run(&self, home: &Path, args: &[&str]) -> Output {
        Command::new(CRIT)
            .env("CRIT_NO_SELF_UPDATE", "1")
            .args(args)
            .env("HOME", home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env("FIXTURES", self.temp.path())
            .env("PATH", &self.path)
            .output()
            .unwrap()
    }
    fn ok(&self, home: &Path, args: &[&str]) -> String {
        let output = self.run(home, args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
    fn profile(&self, name: &str, kind: &str) -> PathBuf {
        let home = self.temp.path().join(name);
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        symlink(CRIT, bin.join("crit")).unwrap();
        self.ok(&home, &["setup", "profile", kind]);
        home
    }
}
fn load(home: &Path, file: &str) -> Value {
    serde_json::from_slice(&fs::read(home.join(".config/crit").join(file)).unwrap()).unwrap()
}

#[test]
fn ssh_setup_pairs_and_authenticates_both_work_logins_and_preserves_existing_keys() {
    let f = Fixture::new();
    let air = f.profile("Mac work", "work");
    let host = f.profile("workbox", "work");
    assert_eq!(
        load(&air, "settings.json")["enabled"],
        serde_json::json!(["opencode"])
    );
    let args = [
        "link",
        "connect",
        "workbox",
        "--label",
        "Workbox",
        "--as",
        "MacBook Work",
        "--trust-work",
    ];
    std::thread::scope(|scope| {
        let parallel = scope.spawn(|| f.ok(&air, &args));
        f.ok(&air, &args);
        parallel.join().unwrap();
    });
    let local = load(&air, "link.json");
    let remote = load(&host, "link.json");
    assert_eq!(local["peers"][0]["device"], remote["device"]);
    assert_eq!(remote["peers"][0]["device"], local["device"]);
    assert_eq!(local["peers"][0]["label"], "Workbox");
    assert_eq!(remote["peers"][0]["label"], "MacBook Work");
    assert!(local["peers"][0]["key"] == remote["peers"][0]["key"]);
    assert!(remote["peers"][0].get("command").is_none());
    for (home, name) in [(&air, "Workbox"), (&host, "MacBook Work")] {
        assert!(
            f.ok(home, &["link", "trust-work"])
                .contains(&format!("{name}: trusted on both devices"))
        );
    }
    f.ok(&air, &["setup", "profile", "work"]);
    f.ok(&air, &args);
    assert!(local == load(&air, "link.json"));
    assert!(remote == load(&host, "link.json"));

    // Simulate a disconnect between durable writes and resume from either side.
    for (home, before) in [(&air, &local), (&host, &remote)] {
        let mut partial = before.clone();
        partial["peers"] = serde_json::json!([]);
        fs::write(home.join(".config/crit/link.json"), partial.to_string()).unwrap();
        f.ok(&air, &args);
        assert!(local == load(&air, "link.json"));
        assert!(remote == load(&host, "link.json"));
    }
}
#[test]
fn failed_route_replacement_preserves_the_working_route_and_local_grant() {
    let f = Fixture::new();
    let air = f.profile("mac-work", "work");
    let host = f.profile("workbox", "work");
    let alternate = "workbox-alternate";
    symlink(&host, f.temp.path().join(alternate)).unwrap();
    let stop = f.temp.path().join(format!("break-serve-{alternate}"));
    let mut args = [
        "link",
        "connect",
        "workbox",
        "--label",
        "Workbox",
        "--trust-work",
    ];
    f.ok(&air, &args);
    let original = load(&air, "link.json");
    fs::write(&stop, "").unwrap();
    args[2] = alternate;
    for was_allowed in [true, false] {
        if !was_allowed {
            f.ok(&air, &["link", "trust-work", "--remove", "Workbox"]);
        }
        let before = f.ok(&air, &["link", "trust-work"]);
        let failed = f.run(&air, &args);
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stderr).contains("did not pass verification"));
        assert!(load(&air, "link.json") == original);
        assert_eq!(f.ok(&air, &["link", "trust-work"]), before);
    }
    fs::remove_file(stop).unwrap();
    f.ok(&air, &args);
    assert_eq!(load(&air, "link.json")["peers"][0]["command"][3], alternate);
    assert!(
        f.ok(&air, &["link", "trust-work"])
            .contains("Workbox: trusted on both devices")
    );
}

#[test]
fn setup_preserves_personal_settings_and_refuses_cross_profile_or_conflicting_peers() {
    let f = Fixture::new();
    let air = f.profile("Mac personal", "personal");
    let host = f.profile("desktop", "personal");
    let work = f.profile("workbox", "work");
    fs::write(
        air.join(".config/crit/settings.json"),
        r#"{"enabled":["codex"]}"#,
    )
    .unwrap();
    f.ok(&air, &["setup", "profile", "personal"]);
    assert_eq!(
        load(&air, "settings.json")["enabled"],
        serde_json::json!(["codex"])
    );
    let identity = load(&air, "link.json");
    assert!(!f.run(&air, &["setup", "profile", "work"]).status.success());
    assert!(
        !f.run(&air, &["link", "connect", "workbox"])
            .status
            .success()
    );
    assert!(
        !f.run(&air, &["link", "connect", "desktop", "--trust-work"])
            .status
            .success()
    );
    assert!(load(&air, "link.json") == identity);
    assert_eq!(
        load(&work, "link.json")["peers"].as_array().unwrap().len(),
        0
    );

    let args = [
        "link", "connect", "desktop", "--as", "Air", "--label", "Linux",
    ];
    f.ok(&air, &args);
    let before = load(&host, "link.json");
    let other = f.profile("other", "personal");
    assert!(!f.run(&other, &args).status.success());
    assert!(before == load(&host, "link.json"));
    assert_eq!(
        load(&other, "link.json")["peers"].as_array().unwrap().len(),
        0
    );
    let mut changed = load(&air, "link.json");
    changed["peers"][0]["key"] = "0".repeat(64).into();
    fs::write(air.join(".config/crit/link.json"), changed.to_string()).unwrap();
    assert!(!f.run(&air, &args).status.success());
    assert!(before == load(&host, "link.json"));
    assert!(changed == load(&air, "link.json"));
}

#[test]
fn retire_only_the_named_personal_grant_after_the_replacement_ssh_route_works() {
    let f = Fixture::new();
    let host = f.profile("workbox", "work");
    let old = f.profile("personal", "personal");
    let new = f.profile("work", "work");
    let invite = f.ok(&host, &["link", "invite", "MacBook"]);
    f.ok(
        &old,
        &[
            "link",
            "pair",
            "Workbox",
            "--code",
            invite.trim(),
            "--ssh",
            "workbox",
        ],
    );
    f.ok(&host, &["link", "trust-work", "MacBook"]);
    let old_id = load(&old, "link.json")["device"]
        .as_str()
        .unwrap()
        .to_owned();
    let enabled = || load(&host, "work-access.json").get(&old_id).is_some();
    let args = [
        "link",
        "connect",
        "workbox",
        "--as",
        "MacBook Work",
        "--trust-work",
        "--retire-personal",
        "MacBook",
    ];
    let stop = host.join("break-serve");
    fs::write(&stop, "").unwrap();
    assert!(!f.run(&new, &args).status.success());
    assert!(enabled());
    fs::remove_file(stop).unwrap();
    let mut wrong = args;
    wrong[7] = "MacBook Work";
    assert!(!f.run(&new, &wrong).status.success());
    assert!(enabled());
    f.ok(&new, &args);
    f.ok(&new, &args);
    assert!(!enabled());
    let grants = f.ok(&host, &["link", "trust-work"]);
    assert!(grants.contains("MacBook: work access off"));
    assert!(grants.contains("MacBook Work: trusted on both devices"));
}
