//! Upgrade the selected executable through the installation that owns it.
use super::{Check, UpdateLease, UpdateProcess, command_version, locate};
use anyhow::{Context, Result, ensure};
use semver::Version;
use serde_json::Value;
use std::{
    ffi::OsStr,
    fs::File,
    path::{Path, PathBuf},
    sync::Mutex,
};

// Explicit installs and CLIs delegating to the same package manager must
// not write to its package tree concurrently. Read-only probes can run in parallel.
static NPM: Mutex<()> = Mutex::new(());
static BREW: Mutex<()> = Mutex::new(());
// Only one query should refresh taps at a time. Don't make a current
// agent wait for another agent's download and installation.
static BREW_CATALOG: Mutex<()> = Mutex::new(());

pub(super) fn writer(path: &Path) -> Option<std::sync::MutexGuard<'static, ()>> {
    let binary = path.canonicalize().ok()?;
    let lock = binary
        .ancestors()
        .find_map(|dir| match dir.file_name()?.to_str()? {
            "node_modules" => Some(&NPM),
            "Cellar" | "Caskroom" => Some(&BREW),
            _ => None,
        })?;
    Some(lock.lock().unwrap_or_else(|error| error.into_inner()))
}

pub(super) fn npm_prefix(path: &Path, entry: &str) -> Option<PathBuf> {
    let binary = path.canonicalize().ok()?;
    let layout = Path::new("lib/node_modules").join(entry);
    if !binary.ends_with(&layout) {
        return None;
    }
    binary
        .ancestors()
        .nth(layout.components().count())
        .map(Path::to_owned)
}

pub(super) fn npm_install(
    lease: &UpdateLease,
    path: &Path,
    package: &str,
    prefix: &Path,
    published: &Version,
) -> Result<()> {
    let npm = locate("npm")?.context("npm is required to update this installation")?;
    let target = format!("{package}@{published}");
    let _writer = NPM.lock().unwrap_or_else(|error| error.into_inner());
    lease
        .install(
            &npm,
            &[
                OsStr::new("install"),
                OsStr::new("--global"),
                OsStr::new("--include=optional"),
                OsStr::new("--prefix"),
                prefix.as_os_str(),
                OsStr::new(&target),
            ],
        )?
        .wait()?;
    verify_update(path, published)
}

pub(super) fn verify_update(path: &Path, published: &Version) -> Result<()> {
    let actual = command_version(path)?;
    ensure!(
        !actual.cmp_precedence(published).is_lt(),
        "{} still reports {actual} after updating to {published}",
        path.display()
    );
    Ok(())
}

// A tap and homebrew/core can ship different major versions under the
// same name. Use the installed keg's receipt, not the current search order.
fn formula_name(binary: &Path, rack: &Path, name: &str) -> Result<String> {
    let version = binary
        .strip_prefix(rack)?
        .components()
        .next()
        .context("missing keg version")?;
    let receipt = rack.join(version).join("INSTALL_RECEIPT.json");
    let file = match File::open(receipt) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(name.to_owned()),
        Err(error) => return Err(error.into()),
    };
    let receipt: Value =
        serde_json::from_reader(file).context("read Homebrew installation receipt")?;
    let Some(tap) = receipt["source"]["tap"].as_str() else {
        return Ok(name.to_owned());
    };
    if tap == "homebrew/core" {
        return Ok(name.to_owned());
    }
    let valid = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_alphanumeric())
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    ensure!(
        tap.split_once('/')
            .is_some_and(|(owner, repo)| valid(owner) && valid(repo)),
        "invalid Homebrew tap"
    );
    Ok(format!("{tap}/{name}"))
}

/// Use the Homebrew installation owning the symlink, including custom prefixes.
/// A pinned or current build is handled here too: never fall through to a
/// second installer that could replace it.
pub(super) fn brew(
    lease: &UpdateLease,
    path: &Path,
    names: &[&str],
    install: bool,
) -> Result<Option<Check>> {
    let binary = path.canonicalize()?;
    let Some((prefix, rack, name, cask)) = binary.ancestors().find_map(|dir| {
        let name = dir.file_name()?.to_str()?;
        if !names.contains(&name) {
            return None;
        }
        let parent = dir.parent()?;
        let cask = match parent.file_name()?.to_str()? {
            "Caskroom" => true,
            "Cellar" => false,
            _ => return None,
        };
        Some((parent.parent()?, dir, name, cask))
    }) else {
        return Ok(None);
    };
    let brew = prefix.join("bin/brew");
    let (kind, group, target) = if cask {
        ("--cask", "casks", name.to_owned())
    } else {
        ("--formula", "formulae", formula_name(&binary, rack, name)?)
    };
    // Unlike `info`, `outdated` refreshes stale Homebrew metadata.
    let catalog = BREW_CATALOG
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let matches = |package: &Value| {
        package["name"]
            .as_str()
            .is_some_and(|s| s == target || (target == name && s.rsplit('/').next() == Some(name)))
    };
    let stdout = UpdateProcess::probe_output_allowing(
        &brew,
        &["outdated", "--json=v2", kind, &target],
        // A named query exits 1 when an update exists. Keep ordinary errors
        // (including exit 1 with no matching result) in the private log.
        |status, stdout| {
            status.code() == Some(1)
                && serde_json::from_reader::<_, Value>(stdout).is_ok_and(|info| {
                    info[group]
                        .as_array()
                        .is_some_and(|items| items.iter().any(matches))
                })
        },
    )?;
    drop(catalog);
    let info: Value = serde_json::from_reader(stdout).context("read Homebrew updates")?;
    let packages = info[group]
        .as_array()
        .context("missing Homebrew update list")?;
    if packages.is_empty() {
        return Ok(Some(Check::Ready));
    }
    let package = packages
        .iter()
        .find(|item| matches(item))
        .with_context(|| format!("Homebrew did not report {name}"))?;
    if package["pinned"] == true {
        return Ok(Some(Check::Ready));
    }
    let release = package["current_version"]
        .as_str()
        .context("missing Homebrew release version")?;
    // Formula revisions are appended to the package version, not the CLI's version.
    let revision = release
        .rsplit_once('_')
        .filter(|(_, n)| !cask && n.parse::<u32>().is_ok());
    let published = super::parse_version(revision.map_or(release, |(base, _)| base))?;
    let installed = command_version(path)?;
    if published.pre.is_empty()
        && installed.pre.is_empty()
        && (published.cmp_precedence(&installed).is_gt()
            || (revision.is_some() && published.cmp_precedence(&installed).is_eq()))
    {
        if !install {
            return Ok(Some(Check::Available(format!(
                "{name} {release} is available (installed {installed}). Run `brew upgrade {kind} {target}` to install it."
            ))));
        }
        let _writer = BREW.lock().unwrap_or_else(|error| error.into_inner());
        lease.install(&brew, &["upgrade", kind, &target])?.wait()?;
        verify_update(path, &published)?;
    }
    Ok(Some(Check::Ready))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn homebrew_uses_the_installed_tap_and_never_invokes_a_second_installer() {
        use crate::updates::{Agent, check_and_update, check_opencode, policy::OpenCode};
        for (program, formula, tap, version) in [
            ("omp", "omp", "can1357/tap", "omp/"),
            ("opencode", "opencode-v2", "anomalyco/tap", "opencode v"),
            ("opencode", "opencode", "anomalyco/tap", "opencode v"),
            ("opencode", "opencode", "homebrew/core", "opencode v"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            let keg = dir.path().join("Cellar").join(formula).join("2.0.0");
            fs::create_dir_all(&bin).unwrap();
            fs::create_dir_all(keg.join("bin")).unwrap();
            fs::write(
                keg.join("INSTALL_RECEIPT.json"),
                serde_json::json!({"source":{"tap":tap}}).to_string(),
            )
            .unwrap();
            let binary = keg.join("bin").join(program);
            let cli = bin.join(program);
            fs::write(
                &binary,
                format!(
                    r#"#!/bin/sh
[ "$*" = --version ] || exit 3
if [ -f "${{0%/*}}/updated" ]; then echo '{version}2.0.1'; else echo '{version}2.0.0'; fi
"#
                ),
            )
            .unwrap();
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
            std::os::unix::fs::symlink(binary, &cli).unwrap();
            let target = if tap == "homebrew/core" {
                formula.to_owned()
            } else {
                format!("{tap}/{formula}")
            };
            let manager = bin.join("brew");
            fs::write(&manager, format!(r#"#!/bin/sh
case "$*" in
  'outdated --json=v2 --formula {target}') echo '{{"formulae":[{{"name":"{target}","current_version":"2.0.1_1","pinned":false}}]}}'; exit 1 ;;
  'upgrade --formula {target}') : > "${{0%/*}}/updated" ;;
  *) exit 2 ;;
esac
"#)).unwrap();
            fs::set_permissions(manager, fs::Permissions::from_mode(0o700)).unwrap();
            let lease = UpdateLease::test();
            if program == "omp" {
                check_and_update(&lease, Agent::Omp, &cli, None).unwrap();
            } else {
                let check = |mode| {
                    check_opencode(&lease, &cli, Some(mode), |_| {
                        panic!("npm lookup for a Homebrew CLI")
                    })
                    .unwrap()
                };
                assert!(matches!(check(OpenCode::NoNetwork), Check::Ready));
                assert!(
                    matches!(check(OpenCode::Notify), Check::Available(message) if message.contains(&target))
                );
                assert!(matches!(check(OpenCode::Disable), Check::Available(_)));
                assert!(!bin.join("updated").exists());
                assert!(matches!(check(OpenCode::Auto), Check::Ready));
            }
            assert!(bin.join("updated").exists(), "{target}");
        }
    }

    #[test]
    fn gemini_homebrew_formula_obeys_notify_only_and_verifies_upgrades() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let gemini = dir.path().join("Cellar/gemini-cli/0.1.0/bin/gemini");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(gemini.parent().unwrap()).unwrap();
        fs::write(
            &gemini,
            r#"#!/bin/sh
[ "$1" = --version ] || exit 2
if [ -f "$0.updated" ]; then echo 0.2.0; else echo 0.1.0; fi
"#,
        )
        .unwrap();
        fs::set_permissions(&gemini, fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(gemini, bin.join("gemini")).unwrap();
        let manager = bin.join("brew");
        fs::write(&manager, r#"#!/bin/sh
case "$*" in
  'outdated --json=v2 --formula gemini-cli') echo '{"formulae":[{"name":"vendor/tap/gemini-cli","current_version":"0.2.0","pinned":false}]}'; exit 1 ;;
  'upgrade --formula gemini-cli') : > "${0%/*}/gemini.updated" ;;
  *) exit 2 ;;
esac
"#).unwrap();
        fs::set_permissions(manager, fs::Permissions::from_mode(0o700)).unwrap();
        let lease = UpdateLease::test();
        let check = |install| brew(&lease, &bin.join("gemini"), &["gemini-cli"], install).unwrap();
        assert!(
            matches!(check(false), Some(Check::Available(message)) if message.contains("brew upgrade --formula gemini-cli"))
        );
        assert!(!bin.join("gemini.updated").exists());
        assert!(matches!(check(true), Some(Check::Ready)));
        assert!(bin.join("gemini.updated").exists());
    }
}
