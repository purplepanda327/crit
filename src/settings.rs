use crate::intent::Agent;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

const DEFAULT_PROJECTS_DIR: &str = if cfg!(target_os = "macos") {
    "code"
} else {
    "development"
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Picker order. The first enabled agent is also the default launch choice.
    pub enabled: Vec<Agent>,
    #[serde(default, skip_serializing_if = "LinkedCodexView::is_native")]
    pub linked_codex_view: LinkedCodexView,
    /// Base for project discovery and relative paths in this profile's folder pickers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects_dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LinkedCodexView {
    #[default]
    Native,
    Mirror,
}

impl LinkedCodexView {
    pub fn is_native(&self) -> bool {
        *self == Self::Native
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: vec![Agent::Omp, Agent::OpenCode],
            linked_codex_view: LinkedCodexView::Native,
            projects_dir: None,
        }
    }
}

impl Settings {
    pub fn path() -> Result<PathBuf> {
        let config = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let home = env::var_os("HOME").map(PathBuf::from);
        settings_path(config.as_deref(), home.as_deref())
    }

    pub fn load() -> Result<Self> {
        Self::read_from(&Self::path()?)
    }

    pub fn default_agent(&self) -> Agent {
        self.enabled.first().copied().unwrap_or(Agent::Shell)
    }

    pub fn allows(&self, agent: Agent) -> bool {
        agent == Agent::Shell || self.enabled.contains(&agent)
    }

    /// A missing projects folder stays selected, including on a fresh login.
    pub(crate) fn project_root(&self, fallback: &Path) -> PathBuf {
        let home = env::var_os("HOME").map(PathBuf::from);
        self.project_root_in(fallback, home.as_deref().filter(|path| path.is_absolute()))
    }

    fn project_root_in(&self, fallback: &Path, home: Option<&Path>) -> PathBuf {
        let folder = self
            .projects_dir
            .as_deref()
            .unwrap_or(Path::new(DEFAULT_PROJECTS_DIR));
        if folder.is_absolute() {
            folder.to_owned()
        } else {
            home.map(|home| home.join(folder.strip_prefix("~").unwrap_or(folder)))
                .unwrap_or_else(|| fallback.to_owned())
        }
    }

    /// Read and change only the chosen preference, including when another Crit window
    /// saves a different preference concurrently. Keep the directory lock through rename.
    pub(crate) fn edit(path: &Path, change: impl FnOnce(&mut Self, bool)) -> Result<Self> {
        let dir = path.parent().context("settings path has no parent")?;
        fs::create_dir_all(dir)?;
        let lock = fs::File::open(dir)?;
        lock.lock().context("locking profile settings")?;
        let exists = path.try_exists()?;
        let previous = Self::read_from(path)?;
        let mut next = previous.clone();
        change(&mut next, exists);
        if !exists || next != previous {
            next.write_to(path)?;
        }
        Ok(next)
    }

    fn validate(&self) -> Result<()> {
        if let Some(folder) = &self.projects_dir {
            ensure!(
                !folder.as_os_str().is_empty(),
                "projects_dir must name a folder"
            );
            ensure!(
                folder.is_absolute()
                    || env::var_os("HOME").is_some_and(|home| Path::new(&home).is_absolute()),
                "a home-relative projects_dir requires an absolute HOME"
            );
        }
        for (index, agent) in self.enabled.iter().enumerate() {
            ensure!(*agent != Agent::Shell, "the shell is always available");
            ensure!(
                !self.enabled[..index].contains(agent),
                "duplicate enabled agent {:?}",
                agent.as_str()
            );
        }
        Ok(())
    }

    pub(crate) fn read_from(path: &Path) -> Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let settings: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("reading settings from {}", path.display()))?;
        settings
            .validate()
            .with_context(|| format!("invalid settings in {}", path.display()))?;
        Ok(settings)
    }

    pub(crate) fn write_to(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let directory = path.parent().context("settings path has no parent")?;
        fs::create_dir_all(directory)
            .with_context(|| format!("creating settings directory {}", directory.display()))?;
        let mut file = tempfile::NamedTempFile::new_in(directory)
            .with_context(|| format!("creating temporary settings in {}", directory.display()))?;
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(path)
            .with_context(|| format!("replacing settings in {}", path.display()))?;
        fs::File::open(directory)?.sync_all()?;
        Ok(())
    }
}

pub(crate) fn projects_dir_cli(args: &[OsString]) -> Result<()> {
    const USAGE: &str = "usage: crit settings projects-dir [PATH|--reset]";
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let path = Settings::path()?;
    let settings = match args {
        [] => Settings::read_from(&path)?,
        [flag] if flag == "--reset" && !path.try_exists()? => Settings::default(),
        [folder] if folder == "--reset" || !folder.as_encoded_bytes().starts_with(b"-") => {
            Settings::edit(&path, |settings, _| {
                settings.projects_dir = (folder != "--reset").then(|| PathBuf::from(folder));
            })?
        }
        _ => anyhow::bail!(USAGE),
    };
    let directory = settings.project_root(&env::current_dir().unwrap_or_default());
    ensure!(
        directory.is_absolute(),
        "unable to resolve the projects folder"
    );
    println!("{}", directory.display());
    Ok(())
}

fn settings_path(config: Option<&Path>, home: Option<&Path>) -> Result<PathBuf> {
    if let Some(root) = config.filter(|p| p.is_absolute()) {
        return Ok(root.join("crit/settings.json"));
    }
    let home = home
        .filter(|p| p.is_absolute())
        .context("an absolute XDG_CONFIG_HOME or HOME is required for Crit settings")?;
    Ok(home.join(".config/crit/settings.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_search_uses_the_login_folder_and_scopes_explicit_roots() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("launch");
        let settings = Settings::default();
        for login in ["personal", "work"] {
            let home = dir.path().join(login);
            let root = home.join(DEFAULT_PROJECTS_DIR);
            assert_eq!(settings.project_root_in(&fallback, Some(&home)), root);
            fs::create_dir_all(&root).unwrap();
            assert_eq!(settings.project_root_in(&fallback, Some(&home)), root);
            for configured in ["my repos", "~/my repos"] {
                let custom = Settings {
                    projects_dir: Some(configured.into()),
                    ..Settings::default()
                };
                assert_eq!(
                    custom.project_root_in(&fallback, Some(&home)),
                    home.join("my repos")
                );
            }
        }
        let external = Settings {
            projects_dir: Some(fallback.clone()),
            ..Settings::default()
        };
        assert_eq!(external.project_root_in(dir.path(), None), fallback);
    }

    #[test]
    fn paths_follow_the_active_profile() {
        let home = Some(Path::new("/home/test"));
        for config in [None, Some(Path::new("")), Some(Path::new("relative"))] {
            assert_eq!(
                settings_path(config, home).unwrap(),
                Path::new("/home/test/.config/crit/settings.json")
            );
        }
        assert_eq!(
            settings_path(Some(Path::new("/work/config")), home).unwrap(),
            Path::new("/work/config/crit/settings.json")
        );
        assert!(settings_path(None, None).is_err());
    }

    #[test]
    fn profile_choices_round_trip_and_allow_shell_only() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("personal/crit/settings.json");
        let work = dir.path().join("work/crit/settings.json");
        assert_eq!(Settings::read_from(&host).unwrap(), Settings::default());
        assert!(!host.exists());

        let work_settings = Settings {
            enabled: vec![Agent::OpenCode],
            linked_codex_view: LinkedCodexView::Mirror,
            projects_dir: Some("~/code".into()),
        };
        work_settings.write_to(&work).unwrap();
        let settings = Settings::read_from(&work).unwrap();
        assert_eq!(settings.default_agent(), Agent::OpenCode);
        assert!(settings.allows(Agent::OpenCode));
        assert!(!settings.allows(Agent::Omp));
        assert!(settings.allows(Agent::Shell));

        Settings {
            enabled: vec![],
            ..Settings::default()
        }
        .write_to(&host)
        .unwrap();
        assert_eq!(
            Settings::read_from(&host).unwrap().default_agent(),
            Agent::Shell
        );
        assert_eq!(Settings::read_from(&work).unwrap(), work_settings);
    }

    #[test]
    fn invalid_selections_leave_existing_settings_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        for data in [
            r#"{"enabled":["opencode","opencode"]}"#,
            r#"{"enabled":["shell"]}"#,
            r#"{"enabled":["unknown"]}"#,
            r#"{"enabled":[],"projects_dir":""}"#,
            "{}",
        ] {
            fs::write(&path, data).unwrap();
            assert!(Settings::read_from(&path).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), data);
        }
        Settings::default().write_to(&path).unwrap();
        assert!(
            Settings {
                enabled: vec![Agent::Shell],
                ..Settings::default()
            }
            .write_to(&path)
            .is_err()
        );
        assert_eq!(Settings::read_from(&path).unwrap(), Settings::default());
    }
}
