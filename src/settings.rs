use crate::intent::Agent;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Picker order. The first enabled agent is also the default launch choice.
    pub enabled: Vec<Agent>,
    #[serde(default, skip_serializing_if = "LinkedCodexView::is_native")]
    pub linked_codex_view: LinkedCodexView,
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

    fn validate(&self) -> Result<()> {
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
