//! The workspace's own Docker Compose configuration. The shared check stack has its own manifest.
mod output;
use super::{COMPOSE_FILES, Service, output_within, service_status};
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

#[derive(Clone, Debug)]
pub(crate) enum Operation {
    Refresh,
    Start(String),
    Stop(String),
    StartAll,
    Down,
}

pub(crate) fn run(path: &Path, operation: Operation) -> Result<Vec<Service>> {
    let config = args(path)?;
    let run = |args: &[&str], label: &str, seconds| {
        output_within(
            Command::new("docker")
                .current_dir(path)
                .args(&config)
                .args(args),
            label,
            Duration::from_secs(seconds),
        )
    };
    let names = run(&["config", "--services"], "Read Compose services", 15)?;
    let names = std::str::from_utf8(&names.stdout).context("Invalid Compose service names")?;
    let read = |exact| inventory(names, checked_rows(path, &config, exact)?);
    let before = read(!matches!(operation, Operation::Refresh))?;
    if let Operation::Start(name) | Operation::Stop(name) = &operation {
        ensure!(
            before.iter().any(|row| row.name == *name),
            "This service is no longer configured. Refresh the list."
        );
    }
    match operation {
        Operation::Refresh => return Ok(before),
        Operation::Start(name) => {
            run(
                &["up", "--detach", "--", &name],
                "Start Compose service",
                300,
            )?;
        }
        Operation::Stop(name) => {
            run(&["stop", "--", &name], "Stop Compose service", 90)?;
        }
        Operation::StartAll => {
            run(&["up", "--detach"], "Start Compose project", 300)?;
        }
        Operation::Down => {
            run(&["down"], "Stop Compose project", 120)?;
        }
    }
    read(false).context("Compose finished but the updated service status could not be read")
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

fn inventory(names: &str, rows: Vec<serde_json::Value>) -> Result<Vec<Service>> {
    let mut running: BTreeMap<_, _> = service_status("", rows)?
        .services
        .into_iter()
        .map(|row| (row.name.clone(), row))
        .collect();
    let mut services = Vec::new();
    for name in names.lines().filter(|name| !name.is_empty()) {
        ensure!(
            !name.chars().any(char::is_control),
            "Invalid control character in Compose service name"
        );
        services.push(running.remove(name).unwrap_or_else(|| Service {
            name: name.into(),
            state: "stopped".into(),
            ..Default::default()
        }));
    }
    services.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(services)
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
    fn configured_servers_include_unstarted_services_and_protect_other_projects() {
        let path = Path::new("/work/app");
        let rows=br#"[{"Service":"web","State":"running","Health":"healthy","Publishers":[{"PublishedPort":3030,"TargetPort":80,"Protocol":"tcp"}]},{"Service":"orphan","State":"exited"}]"#;
        let found = inventory("web\nworker\n", super::super::status_rows(rows).unwrap()).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].ports[0].host, 3030);
        assert_eq!(found[1].state, "stopped");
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
