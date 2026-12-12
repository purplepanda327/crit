use super::locate;
use super::{
    Check, UpdateLease, UpdateProcess, installer, package_version, release_json, release_version,
};
use crate::intent::Agent;
use anyhow::{Context, Result};
use semver::Version;
use serde_json::Value;
use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
const CLAUDE_MANAGED_SETTINGS: &str = "/etc/claude-code/managed-settings.json";
#[cfg(not(target_os = "linux"))]
const CLAUDE_MANAGED_SETTINGS: &str =
    "/Library/Application Support/ClaudeCode/managed-settings.json";
#[cfg(target_os = "linux")]
const GEMINI_SYSTEM_DIR: &str = "/etc/gemini-cli";
#[cfg(not(target_os = "linux"))]
const GEMINI_SYSTEM_DIR: &str = "/Library/Application Support/GeminiCli";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenCode {
    NoNetwork,
    Disable,
    Notify,
    Auto,
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn config(path: &Path) -> Result<Option<Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    jsonc_parser::parse_to_serde_value(&text, &Default::default())
        .with_context(|| format!("read {}", path.display()))
}

fn enabled(value: &str) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true")
}

pub(super) fn opencode() -> Result<Option<OpenCode>> {
    if env::var("OPENCODE_DISABLE_AUTOUPDATE").is_ok_and(|s| enabled(&s)) {
        return Ok(Some(OpenCode::NoNetwork));
    }
    let root = env_path("XDG_CONFIG_HOME")
        .or_else(|| env_path("HOME").map(|home| home.join(".config")))
        .context("OpenCode config directory is unset")?;
    opencode_in(&root.join("opencode"))
}

// OpenCode 2's release checker reads these host files in order. The last explicit
// policy wins. cli.json controls the terminal UI and does not participate.
pub(super) fn opencode_in(dir: &Path) -> Result<Option<OpenCode>> {
    for name in ["opencode.jsonc", "opencode.json", "config.json"] {
        let Some(settings) = config(&dir.join(name))? else {
            continue;
        };
        let mode = match settings.get("update") {
            Some(value) => value.as_str(),
            None => match &settings["autoupdate"] {
                Value::Bool(false) => Some("disable"),
                Value::Bool(true) => Some("auto"),
                value => value.as_str().filter(|&s| s == "notify"),
            },
        };
        match mode {
            Some("disable") => return Ok(Some(OpenCode::Disable)),
            Some("notify") => return Ok(Some(OpenCode::Notify)),
            Some("auto") => return Ok(Some(OpenCode::Auto)),
            _ => {}
        }
    }
    Ok(None)
}

const GEMINI: &str = "@google/gemini-cli";

pub(super) fn check_managed(
    lease: &UpdateLease,
    agent: Agent,
    path: &Path,
    project: Option<&Path>,
) -> Result<Check> {
    let binary = path.canonicalize()?;
    if binary.starts_with("/nix/store") {
        return Ok(Check::Ready);
    }
    let (install, notify) = if agent == Agent::Claude {
        let enabled = claude_updates(project)?;
        (enabled, enabled)
    } else {
        gemini_policy(project)?
    };
    if !install && !notify {
        return Ok(Check::Ready);
    }

    #[cfg(target_os = "linux")]
    if matches!(path.parent(), Some(dir) if dir == Path::new("/usr/bin") || dir == Path::new("/bin"))
        && let Some(check) = system_package(agent, path, locate)?
    {
        return Ok(if notify { check } else { Check::Ready });
    }
    let packages: &[&str] = if agent == Agent::Claude {
        &["claude-code", "claude-code@latest"]
    } else {
        &["gemini-cli"]
    };
    if let Some(check) = installer::brew(lease, path, packages, install)? {
        return Ok(check);
    }
    if agent == Agent::Claude {
        // Native and legacy npm installs know their own release channel and pins.
        return lease.native(path, &["update"]);
    }
    if let Some(prefix) = installer::npm_prefix(path, "@google/gemini-cli/dist/index.js")
        .or_else(|| installer::npm_prefix(path, "@google/gemini-cli/bundle/gemini.js"))
        && let Some(installed) = package_version(path, GEMINI, "gemini")
    {
        if !installed.pre.is_empty() {
            return Ok(Check::Ready);
        }
        // Use the configured registry, even for a non-default npm prefix.
        let npm = locate("npm")?.context("npm is required to update Gemini CLI")?;
        let metadata = UpdateProcess::probe_json(
            &npm,
            &["view", "@google/gemini-cli@latest", "version", "--json"],
        )?;
        let latest = Version::parse(
            metadata
                .as_str()
                .context("missing Gemini release version")?,
        )?;
        if latest.pre.is_empty() && latest.cmp_precedence(&installed).is_gt() {
            if install {
                installer::npm_install(lease, path, GEMINI, &prefix, &latest)?;
            } else if notify {
                return Ok(Check::Available(format!(
                    "Gemini CLI {latest} is available (installed {installed}). Run `npm install -g @google/gemini-cli@{latest}` to install it."
                )));
            }
        }
    } else if notify && executable_image(&binary) {
        // A standalone Gemini binary has no in-place updater.
        let info = release_json("https://registry.npmjs.org/@google%2Fgemini-cli/latest")?;
        let latest = release_version(&info, GEMINI)?;
        return compare(
            agent,
            path,
            &latest,
            "download the new binary from github.com/google-gemini/gemini-cli/releases",
        );
    }
    Ok(Check::Ready)
}

fn executable_image(path: &Path) -> bool {
    let mut header = [0; 4];
    fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok()
        && native_image_magic(header)
}

#[cfg(target_os = "linux")]
fn native_image_magic(header: [u8; 4]) -> bool {
    &header == b"\x7fELF"
}

#[cfg(not(target_os = "linux"))]
fn native_image_magic(header: [u8; 4]) -> bool {
    // Apple Silicon's 64-bit Mach-O or a universal Mach-O container.
    matches!(
        u32::from_be_bytes(header),
        0xcffa_edfe | 0xcafe_babe | 0xcafe_babf
    )
}

fn claude_updates(project: Option<&Path>) -> Result<bool> {
    let names = [
        "DISABLE_AUTOUPDATER",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
        "DISABLE_UPDATES",
    ];
    let mut values = names.map(|name| env::var(name).is_ok_and(|s| enabled(&s)));
    let user =
        env_path("CLAUDE_CONFIG_DIR").or_else(|| env_path("HOME").map(|home| home.join(".claude")));
    let mut files = vec![PathBuf::from(CLAUDE_MANAGED_SETTINGS)];
    if let Some(dir) = user {
        files.push(dir.join("settings.json"));
    }
    let cwd = env::current_dir().ok();
    for dir in cwd
        .as_deref()
        .into_iter()
        .chain(project.filter(|p| Some(*p) != cwd.as_deref()))
    {
        files.push(dir.join(".claude/settings.json"));
        files.push(dir.join(".claude/settings.local.json"));
    }
    for path in files {
        if let Some(settings) = config(&path)? {
            for (i, key) in names.iter().enumerate() {
                values[i] |= settings["env"][key].as_str().is_some_and(enabled);
            }
        }
    }
    Ok(!values.into_iter().any(|flag| flag))
}

fn gemini_policy(project: Option<&Path>) -> Result<(bool, bool)> {
    let mut install = true;
    let mut notify = true;
    let mut files = vec![
        env_path("GEMINI_CLI_SYSTEM_DEFAULTS_PATH")
            .unwrap_or_else(|| Path::new(GEMINI_SYSTEM_DIR).join("system-defaults.json")),
    ];
    if let Some(home) = env_path("GEMINI_CLI_HOME").or_else(|| env_path("HOME")) {
        files.push(home.join(".gemini/settings.json"));
    }
    let cwd = env::current_dir().ok();
    if let Some(cwd) = &cwd {
        files.push(cwd.join(".gemini/settings.json"));
    }
    files.push(
        env_path("GEMINI_CLI_SYSTEM_SETTINGS_PATH")
            .unwrap_or_else(|| Path::new(GEMINI_SYSTEM_DIR).join("settings.json")),
    );
    for file in files {
        if let Some(settings) = config(&file)? {
            let general = &settings["general"];
            install = general["enableAutoUpdate"].as_bool().unwrap_or(install);
            notify = general["enableAutoUpdateNotification"]
                .as_bool()
                .unwrap_or(notify);
        }
    }
    // An explicit --repo can further restrict the policies of the calling environment.
    if let Some(dir) = project.filter(|p| Some(*p) != cwd.as_deref())
        && let Some(settings) = config(&dir.join(".gemini/settings.json"))?
    {
        let general = &settings["general"];
        install &= general["enableAutoUpdate"].as_bool().unwrap_or(true);
        notify &= general["enableAutoUpdateNotification"]
            .as_bool()
            .unwrap_or(true);
    }
    Ok((install, notify))
}

fn read_command(path: &Path, args: &[&str]) -> Result<String> {
    let mut process = UpdateProcess::probe(path, args)?;
    process.wait()?;
    process.diagnostic()
}

fn compare(agent: Agent, path: &Path, latest: &Version, instruction: &str) -> Result<Check> {
    let output = read_command(path, &["--version"])?;
    let current = output
        .split_whitespace()
        .find_map(|s| Version::parse(s.trim_start_matches('v')).ok())
        .context("could not read installed version")?;
    if latest.cmp_precedence(&current).is_gt() {
        Ok(Check::Available(format!(
            "{} {latest} is available (installed {current}). To upgrade, {instruction}.",
            agent.label()
        )))
    } else {
        Ok(Check::Ready)
    }
}

// Ask the local package database about the actual executable. Evaluate only that
// owner's upgrade candidates and never attempt a system-wide or privileged install.
#[cfg(target_os = "linux")]
fn system_package(
    agent: Agent,
    path: &Path,
    find: impl Fn(&str) -> io::Result<Option<PathBuf>>,
) -> Result<Option<Check>> {
    let Some(path) = path.to_str() else {
        return Ok(None);
    };
    let package = if agent == Agent::Claude {
        "claude-code"
    } else {
        "gemini-cli"
    };
    for (owner, args, manager, query, command) in [
        (
            "dpkg-query",
            vec!["-S", path],
            "apt",
            vec!["list", "--upgradable", package],
            format!("apt upgrade {package}"),
        ),
        (
            "rpm",
            vec!["-qf", "--qf", "%{NAME}", path],
            "dnf",
            vec![
                "-q",
                "--cacheonly",
                "repoquery",
                "--upgrades",
                "--queryformat",
                "%{name}",
                package,
            ],
            format!("dnf upgrade {package}"),
        ),
        (
            "apk",
            vec!["info", "--who-owns", path],
            "apk",
            vec!["list", "--upgradable", package],
            format!("apk upgrade {package}"),
        ),
        (
            "pacman",
            vec!["-Qoq", path],
            "pacman",
            vec!["-Qu", package],
            "pacman -Syu".into(),
        ),
    ] {
        let Some(tool) = find(owner)? else { continue };
        let Ok(installed) = read_command(&tool, &args) else {
            continue;
        };
        let owned = match owner {
            "dpkg-query" => installed.split_once(':').is_some_and(|(p, _)| p == package),
            "apk" => installed
                .split_whitespace()
                .last()
                .is_some_and(|s| s.starts_with(&format!("{package}-"))),
            _ => installed.trim() == package,
        };
        if !owned {
            continue;
        }
        let manager =
            find(manager)?.with_context(|| format!("{manager} is required to check {package}"))?;
        // pacman -Qu returns 1 for an empty list of upgrades.
        let list = if owner == "pacman" {
            let mut process = UpdateProcess::probe(&manager, &query)?;
            let status = process.wait();
            if status.is_err() && process.child.try_wait()?.and_then(|s| s.code()) != Some(1) {
                status?;
            }
            process.diagnostic()?
        } else {
            read_command(&manager, &query)?
        };
        let newer = list.split_whitespace().any(|s| {
            s == package
                || s.starts_with(&format!("{package}/"))
                || (owner == "apk" && s.starts_with(&format!("{package}-")))
        });
        return Ok(Some(if newer {
            Check::Available(format!(
                "An update for {} is available through your system package manager. Run `{command}` to install it.",
                agent.label()
            ))
        } else {
            Check::Ready
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn standalone_gemini_accepts_thin_and_both_universal_mach_o_formats() {
        for magic in [0xcffa_edfe_u32, 0xcafe_babe, 0xcafe_babf] {
            assert!(native_image_magic(magic.to_be_bytes()));
        }
        assert!(!native_image_magic(*b"#!/b"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn system_upgrade_notice_uses_only_the_installed_packages_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = Path::new("/usr/bin/claude");
        let tool = |name: &str, script: &str| {
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let find = |name: &str| {
            let path = dir.path().join(name);
            Ok(path.is_file().then_some(path))
        };
        tool(
            "dpkg-query",
            "test \"$*\" = '-S /usr/bin/claude' && echo 'other-package: /usr/bin/claude'",
        );
        assert!(
            system_package(Agent::Claude, binary, find)
                .unwrap()
                .is_none()
        );
        tool(
            "dpkg-query",
            "test \"$*\" = '-S /usr/bin/claude' && echo 'claude-code: /usr/bin/claude'",
        );
        tool(
            "apt",
            "test \"$*\" = 'list --upgradable claude-code' && echo 'claude-code/stable 2.1.100 amd64 [upgradable from: 2.1.99]'",
        );
        assert!(
            matches!(system_package(Agent::Claude, binary, find).unwrap(), Some(Check::Available(s)) if s.contains("apt upgrade claude-code"))
        );
        tool("apt", "echo 'Listing...'");
        assert!(matches!(
            system_package(Agent::Claude, binary, find).unwrap(),
            Some(Check::Ready)
        ));
    }

    #[test]
    fn opencode_checks_its_host_policy_with_the_same_precedence_as_v2() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("cli.json"), r#"{"update":"auto"}"#).unwrap();
        assert_eq!(opencode_in(dir).unwrap(), None);
        fs::write(dir.join("config.json"), r#"{"autoupdate":true}"#).unwrap();
        assert_eq!(opencode_in(dir).unwrap(), Some(OpenCode::Auto));
        fs::write(dir.join("opencode.json"), r#"{"autoupdate":false}"#).unwrap();
        assert_eq!(opencode_in(dir).unwrap(), Some(OpenCode::Disable));
        fs::write(
            dir.join("opencode.jsonc"),
            "{/* setting */\"update\":\"notify\",}",
        )
        .unwrap();
        assert_eq!(opencode_in(dir).unwrap(), Some(OpenCode::Notify));
        fs::write(dir.join("opencode.jsonc"), "{}").unwrap();
        assert_eq!(opencode_in(dir).unwrap(), Some(OpenCode::Disable));
    }
}
