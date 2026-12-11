//! The workspace's own Docker Compose configuration. The shared check stack has its own manifest.
mod output;
use super::{COMPOSE_FILES, output_within};
use anyhow::{Context, Result, ensure};
pub(crate) use output::output;
use std::{collections::BTreeMap, path::Path, process::Command, time::Duration};

/// Pin Compose to files in the selected folder. Its upward file discovery could otherwise
/// operate on a parent's services when browsing a nested workspace with no configuration.
pub(crate) fn args(path: &Path) -> Result<Vec<String>> {
    let main = COMPOSE_FILES.iter().find(|name| path.join(name).is_file())
        .context("No Compose file in this workspace. Add compose.yaml or docker-compose.yml to manage its services.")?;
    let mut args = vec!["compose".into(), "--file".into(), (*main).into()];
    if let Some(name) = [
        "compose.override.yaml",
        "compose.override.yml",
        "docker-compose.override.yaml",
        "docker-compose.override.yml",
    ]
    .into_iter()
    .find(|name| path.join(name).is_file())
    {
        args.extend(["--file".into(), name.into()]);
    }
    Ok(args)
}

/// Keep the ownership check next to the one snapshot its caller will consume.
fn checked_rows(path: &Path, config: &[String], exact: bool) -> Result<Vec<serde_json::Value>> {
    let output = output_within(
        Command::new("docker").current_dir(path).args(config).args([
            "ps",
            "--all",
            "--no-trunc",
            "--format",
            "json",
        ]),
        "Read Compose status",
        Duration::from_secs(15),
    )?;
    let rows = super::status_rows(&output.stdout)?;
    verify_owners(path, &rows, exact)?;
    Ok(rows)
}

fn check_owner(path: &Path, dir: &str, managed: bool) -> Result<()> {
    ensure!(
        !managed,
        "These containers belong to a Crit check environment. Use checking tools to manage them."
    );
    ensure!(
        !dir.is_empty(),
        "Docker did not identify the workspace that owns these Compose containers."
    );
    ensure!(
        Path::new(dir) == path || std::fs::canonicalize(dir).is_ok_and(|dir| dir == path),
        "This Compose project is already running from {dir}. Open that workspace to manage it."
    );
    Ok(())
}

fn verify_owners(path: &Path, rows: &[serde_json::Value], mutation: bool) -> Result<()> {
    // Different Compose versions return different fields in 'ps --format json'. Inspect
    // missing labels in one request. Native project names alone can collide across worktrees.
    const DIR: &str = "com.docker.compose.project.working_dir";
    let mut ids = Vec::new();
    for row in rows {
        let labels = &row["Labels"];
        if let Some(dir) = labels[DIR].as_str() {
            check_owner(path, dir, !labels["io.crit.managed"].is_null())?;
            continue;
        }
        // Some versions flatten labels into comma-separated strings. That format
        // cannot distinguish a comma in a path from the start of the next label.
        // Use exact labels for mutations and for explicitly ambiguous read-only paths.
        if !mutation && let Some(labels) = labels.as_str() {
            let mut fields = labels.split(',').filter_map(|l| l.split_once('='));
            if let Some((_, dir)) = fields.clone().find(|(key, _)| *key == DIR)
                && !path.as_os_str().as_encoded_bytes().contains(&b',')
                && labels.split(',').all(|field| field.contains('='))
            {
                check_owner(path, dir, fields.any(|(key, _)| key == "io.crit.managed"))?;
                continue;
            }
        }
        let id = row["ID"].as_str().filter(|id| !id.is_empty()).context(
            "Docker did not return a Compose container ID or structured ownership labels.",
        )?;
        ids.push(id);
    }
    if !ids.is_empty() {
        let output = output_within(
            Command::new("docker")
                .current_dir(path)
                .args([
                    "container",
                    "inspect",
                    "--format",
                    "{{json .Config.Labels}}",
                    "--",
                ])
                .args(&ids),
            "Identify Compose container owners",
            Duration::from_secs(15),
        )?;
        let text = std::str::from_utf8(&output.stdout)?;
        let labels: Vec<BTreeMap<String, String>> = serde_json::Deserializer::from_str(text)
            .into_iter()
            .collect::<std::result::Result<_, _>>()?;
        ensure!(
            labels.len() == ids.len(),
            "Docker could not identify every Compose container. Refresh services."
        );
        for labels in labels {
            check_owner(
                path,
                labels.get(DIR).map_or("", String::as_str),
                labels.contains_key("io.crit.managed"),
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_files_are_pinned_and_discovery_stops_at_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("nested");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(tmp.path().join("compose.yaml"), "").unwrap();
        assert!(args(&sub).is_err());
        std::fs::write(sub.join("docker-compose.yml"), "").unwrap();
        std::fs::write(sub.join("compose.override.yaml"), "").unwrap();
        assert_eq!(
            args(&sub).unwrap(),
            [
                "compose",
                "--file",
                "docker-compose.yml",
                "--file",
                "compose.override.yaml"
            ]
        );
    }
    #[test]
    fn service_operations_refuse_another_projects_containers() {
        let path = Path::new("/work/app");
        for labels in [
            "io.crit.managed=2",
            "com.docker.compose.project.working_dir=/work/other",
        ] {
            let json =
                serde_json::json!({"Service":"web","State":"running","Labels":labels}).to_string();
            assert!(
                verify_owners(
                    path,
                    &super::super::status_rows(json.as_bytes()).unwrap(),
                    false
                )
                .is_err()
            );
        }
    }
}
