//! Upgrade the selected executable through the installation that owns it.
use super::{Check, UpdateLease, UpdateProcess, command_version, locate};
use anyhow::{Context, Result, ensure};
use semver::Version;
use serde_json::Value;
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Mutex,
};

// Explicit installs and CLIs delegating to the same package manager must
// not write to its package tree concurrently. Read-only probes can run in parallel.
static NPM: Mutex<()> = Mutex::new(());
static BREW: Mutex<()> = Mutex::new(());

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
    let Some((prefix, name, cask)) = binary.ancestors().find_map(|dir| {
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
        Some((parent.parent()?, name, cask))
    }) else {
        return Ok(None);
    };
    let brew = prefix.join("bin/brew");
    let (kind, group) = if cask {
        ("--cask", "casks")
    } else {
        ("--formula", "formulae")
    };
    // Unlike `info`, `outdated` refreshes stale Homebrew metadata. It may
    // write to the same taps and cache as another agent's upgrade.
    let _writer = BREW.lock().unwrap_or_else(|error| error.into_inner());
    let matches =
        |package: &Value| package["name"].as_str().and_then(|s| s.rsplit('/').next()) == Some(name);
    let stdout = UpdateProcess::probe_output_allowing(
        &brew,
        &["outdated", "--json=v2", kind, name],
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
    let published = Version::parse(
        package["current_version"]
            .as_str()
            .context("missing Homebrew release version")?,
    )?;
    let installed = command_version(path)?;
    if published.pre.is_empty()
        && installed.pre.is_empty()
        && published.cmp_precedence(&installed).is_gt()
    {
        if !install {
            return Ok(Some(Check::Available(format!(
                "{name} {published} is available (installed {installed}). Run `brew upgrade {kind} {name}` to install it."
            ))));
        }
        lease.install(&brew, &["upgrade", kind, name])?.wait()?;
        verify_update(path, &published)?;
    }
    Ok(Some(Check::Ready))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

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
