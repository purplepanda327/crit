use super::{
    Check, UpdateLease, command_version, installer, package_version, release_json, release_version,
};
use anyhow::{Context, Result, ensure};
use semver::Version;
use std::path::Path;

const PACKAGE: &str = "@openai/codex";

pub(super) fn check(lease: &UpdateLease, path: &Path) -> Result<Check> {
    // Check the running CLI, since npm's launcher and optional native binary can be out of sync.
    if let Some(check) = installer::brew(lease, path, &["codex"], true)? {
        return Ok(check);
    }
    let installed = command_version(path)?;
    if !installed.pre.is_empty() || installed == Version::new(0, 0, 0) {
        return Ok(Check::Ready);
    }
    let npm_package = package_version(path, PACKAGE, "codex").is_some();
    let published = if npm_package {
        let manifest = release_json("https://registry.npmjs.org/@openai%2Fcodex/latest")?;
        let version = release_version(&manifest, PACKAGE)?;
        if version.cmp_precedence(&installed).is_gt() && version.pre.is_empty() {
            // npm can install the JS launcher successfully before its optional native
            // dependency exists. Check this machine's published package first.
            let platform = npm_platform_release(&manifest, &version)?;
            let metadata = release_json(&format!(
                "https://registry.npmjs.org/@openai%2Fcodex/{platform}"
            ))?;
            ensure!(
                release_version(&metadata, PACKAGE)? == platform,
                "Codex platform package did not match {platform}"
            );
        }
        version
    } else {
        let release = release_json("https://api.github.com/repos/openai/codex/releases/latest")?;
        let tag = release["tag_name"]
            .as_str()
            .and_then(|s| s.strip_prefix("rust-v"))
            .context("invalid Codex release tag")?;
        Version::parse(tag).context("invalid Codex release version")?
    };
    let prefix = npm_package.then(|| npm_global_prefix(path)).flatten();
    update_if_needed(lease, path, &installed, &published, prefix.as_deref())?;
    Ok(Check::Ready)
}

fn npm_platform_release(manifest: &serde_json::Value, published: &Version) -> Result<Version> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        arch => arch,
    };
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let platform = format!("{os}-{arch}");
    let release = Version::parse(&format!("{published}-{platform}"))?;
    let name = format!("{PACKAGE}-{platform}");
    ensure!(
        manifest["optionalDependencies"][&name].as_str()
            == Some(&format!("npm:{PACKAGE}@{release}")),
        "Codex release {published} has no matching {name} binary"
    );
    Ok(release)
}

fn npm_global_prefix(path: &Path) -> Option<std::path::PathBuf> {
    installer::npm_prefix(path, "@openai/codex/bin/codex.js")
}

fn update_if_needed(
    lease: &UpdateLease,
    path: &Path,
    installed: &Version,
    published: &Version,
    prefix: Option<&Path>,
) -> Result<()> {
    if !published.pre.is_empty() || !published.cmp_precedence(installed).is_gt() {
        return Ok(());
    }
    if let Some(prefix) = prefix {
        return installer::npm_install(lease, path, PACKAGE, prefix, published);
    }
    // Codex selects its installer for standalone releases and other package managers.
    let _writer = installer::writer(path);
    lease.install(path, &["update"])?.wait()?;
    installer::verify_update(path, published)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn homebrew_codex_only_installs_and_verifies_an_upgrade_offered_by_its_owner() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("brew prefix/bin");
        let build = bin.parent().unwrap().join("Caskroom/codex/0.174.0/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&build).unwrap();
        let cli = bin.join("codex");
        let selected = build.join("codex");
        fs::write(&selected, "#!/bin/sh\n[ \"$1\" = --version ] || exit 2\necho codex-cli \"$(cat \"$0.version\")\"\n").unwrap();
        fs::set_permissions(&selected, fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&selected, &cli).unwrap();
        fs::write(cli.with_extension("version"), "0.174.0").unwrap();
        let brew = bin.join("brew");
        fs::write(&brew, r#"#!/bin/sh
case "$*" in
  'info --json=v2 --cask codex') echo '{"casks":[{"token":"codex","version":"0.174.0","outdated":false}]}' ;;
  'outdated --json=v2 --cask codex') echo 'brew warning' >&2; cat "$0.json"; exit "$(cat "$0.status")" ;;
  'upgrade --cask codex') echo upgrade >> "$0.calls"; [ -f "$0.skip" ] || echo 0.175.0 > "${0%/*}/codex.version" ;;
  *) exit 2 ;;
esac
"#).unwrap();
        fs::set_permissions(&brew, fs::Permissions::from_mode(0o700)).unwrap();
        let response = |status: u8, output: &str| {
            fs::write(brew.with_extension("status"), status.to_string()).unwrap();
            fs::write(brew.with_extension("json"), output).unwrap();
        };
        let lease = UpdateLease::test();
        let available =
            r#"{"casks":[{"name":"codex","current_version":"0.175.0","pinned":false}]}"#;
        for (status, output) in [
            (1, ""),
            (1, "invalid"),
            (1, r#"{"casks":[]}"#),
            (
                1,
                r#"{"casks":[{"name":"other","current_version":"0.175.0"}]}"#,
            ),
            (2, available),
        ] {
            response(status, output);
            let error = check(&lease, &cli).err().unwrap();
            assert!(error.to_string().contains("brew warning"), "{error:#}");
        }
        response(0, r#"{"casks":[]}"#);
        check(&lease, &cli).unwrap();
        response(
            1,
            r#"{"casks":[{"name":"codex","current_version":"0.175.0","pinned":true}]}"#,
        );
        check(&lease, &cli).unwrap();
        assert!(!brew.with_extension("calls").exists());
        response(1, available);
        check(&lease, &cli).unwrap();
        check(&lease, &cli).unwrap();
        assert_eq!(
            fs::read_to_string(brew.with_extension("calls")).unwrap(),
            "upgrade\n"
        );
        fs::write(cli.with_extension("version"), "0.174.0").unwrap();
        fs::write(brew.with_extension("skip"), "").unwrap();
        assert!(
            check(&lease, &cli)
                .err()
                .unwrap()
                .to_string()
                .contains("still reports 0.174.0")
        );
    }

    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn npm_launcher_requires_its_own_platform_release() {
        let published = Version::new(0, 173, 0);
        let mut manifest = serde_json::json!({"optionalDependencies": {"@openai/codex-linux-x64": "npm:@openai/codex@0.173.0-linux-x64"}});
        assert_eq!(
            npm_platform_release(&manifest, &published)
                .unwrap()
                .to_string(),
            "0.173.0-linux-x64"
        );
        manifest["optionalDependencies"]["@openai/codex-linux-x64"] =
            "npm:@openai/codex@0.172.0-linux-x64".into();
        assert!(npm_platform_release(&manifest, &published).is_err());
    }

    #[test]
    fn upgrades_once_and_reports_an_installer_that_updated_another_copy() {
        let temp = tempfile::tempdir().unwrap();
        let cli = temp.path().join("codex");
        let version = temp.path().join("codex.version");
        fs::write(
            &cli,
            r#"#!/bin/sh
case "$1" in
    --version) printf 'codex-cli '; cat "$0.version" ;;
    update) echo yes >> "$0.calls"; [ -e "$0.skip" ] || echo 1.0.0 > "$0.version" ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&version, "0.173.0").unwrap();
        let old = command_version(&cli).unwrap();
        let new = Version::new(1, 0, 0);
        let lease = UpdateLease::test();
        update_if_needed(&lease, &cli, &old, &new, None).unwrap();
        update_if_needed(&lease, &cli, &command_version(&cli).unwrap(), &new, None).unwrap();
        assert_eq!(
            fs::read_to_string(cli.with_extension("calls")).unwrap(),
            "yes\n"
        );
        fs::write(&version, old.to_string()).unwrap();
        fs::write(cli.with_extension("skip"), "").unwrap();
        assert!(
            update_if_needed(&lease, &cli, &old, &new, None)
                .unwrap_err()
                .to_string()
                .contains("still reports 0.173.0")
        );
    }

    #[test]
    fn npm_global_prefix_follows_the_executable_and_excludes_project_local_packages() {
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join("prefix with spaces");
        let entry = global.join("lib/node_modules/@openai/codex/bin/codex.js");
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(&entry, "").unwrap();
        let link = temp.path().join("codex");
        std::os::unix::fs::symlink(&entry, &link).unwrap();
        assert_eq!(
            npm_global_prefix(&link),
            Some(global.canonicalize().unwrap())
        );
        let local = temp
            .path()
            .join("project/node_modules/@openai/codex/bin/codex.js");
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&local, "").unwrap();
        assert!(npm_global_prefix(&local).is_none());
    }
}
