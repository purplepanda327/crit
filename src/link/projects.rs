use super::valid_hex;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{fmt, path::Path};

// 64 projects at the longest path fit one link message.
const MAX_PROJECTS: usize = 64;
const MAX_PATH: usize = 512;

/// The commit a project's history starts from: the same in every clone, whatever its folder
/// or remote URL.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub(crate) struct ProjectKey(String);

impl TryFrom<String> for ProjectKey {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self> {
        ensure!(
            valid_hex(&value, 40) || valid_hex(&value, 64),
            "invalid project key"
        );
        Ok(Self(value))
    }
}

impl fmt::Display for ProjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A project and the main checkout that holds it in one environment.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Project {
    pub key: ProjectKey,
    pub path: String,
}

// Wire projects drop unknown fields, whereas Crit's own files are strict.
#[derive(Deserialize)]
pub(super) struct WireProject {
    key: ProjectKey,
    path: String,
}

impl From<WireProject> for Project {
    fn from(project: WireProject) -> Self {
        let WireProject { key, path } = project;
        Self { key, path }
    }
}

pub(super) fn validate(projects: &[Project]) -> Result<()> {
    ensure!(projects.len() <= MAX_PROJECTS, "too many linked projects");
    for (i, project) in projects.iter().enumerate() {
        ensure!(
            project.path.starts_with('/')
                && project.path.len() <= MAX_PATH
                && !project.path.chars().any(char::is_control),
            "invalid linked project path"
        );
        ensure!(
            !projects[..i].iter().any(|other| other.key == project.key),
            "duplicate linked project"
        );
    }
    Ok(())
}

/// The project that owns `path`, which may be any folder of any of its worktrees.
pub(super) fn identify(path: &Path) -> Result<Project> {
    let repository = crate::worktree::discover(path)?;
    let (checkout, first_commit) = crate::worktree::identity(&repository)?;
    Ok(Project {
        key: first_commit.try_into()?,
        path: checkout
            .into_os_string()
            .into_string()
            .ok()
            .context("a linked project's path must be UTF-8")?,
    })
}

/// Classify an existing pane even when its checkout has never been linked.
pub(crate) fn checkout_key(path: &Path) -> Result<Option<ProjectKey>> {
    let Some(repository) = crate::worktree::discover_optional(path)? else {
        // Git also reports some broken repositories as being outside a worktree.
        for parent in path.ancestors() {
            match parent.join(".git").symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
                Ok(_) => bail!("could not identify this checkout's Git history"),
            }
        }
        return Ok(None);
    };
    crate::worktree::identity_if_initialized(&repository)?
        .map(|(_, key)| key.try_into())
        .transpose()
}

pub(super) fn name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}
