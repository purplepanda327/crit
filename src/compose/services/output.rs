//! The pane reads one checked checkout snapshot. A project name can be reused while logs
//! are running, so every stream follows the container ID captured in that snapshot.
use super::{args, checked_rows};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Write},
    os::unix::process::CommandExt,
    process::{Command, Stdio},
};

pub(crate) fn output(arguments: &[OsString]) -> Result<()> {
    let action = arguments
        .first()
        .and_then(|s| s.to_str())
        .context("Missing Compose project action")?;
    let name = match (action, arguments.get(1), arguments.len()) {
        ("logs", Some(s), 2) => Some(s.to_str().context("Invalid Compose service name")?),
        ("status" | "logs" | "up" | "down", None, 1) => None,
        _ => bail!("Expected a Compose project action and an optional logs service"),
    };
    let path = std::env::current_dir()?;
    let config = args(&path)?;
    let rows = checked_rows(&path, &config, true)?;
    match action {
        "status" => status(&rows, &mut io::stdout().lock()),
        "logs" => logs(&rows, name),
        "up" | "down" => {
            let mut cmd = Command::new("docker");
            cmd.args(config).arg(action);
            if action == "up" {
                cmd.arg("--detach");
            }
            Err(cmd.exec()).context("Could not run Docker Compose")
        }
        _ => unreachable!(),
    }
}

fn status(rows: &[Value], out: &mut impl Write) -> Result<()> {
    // Docker's table renderer and its JSON output are separate ps requests. Render the
    // fields we actually checked so a concurrent replacement cannot change the table.
    const FIELDS: [(&str, &str); 7] = [
        ("Name", "NAME"),
        ("Image", "IMAGE"),
        ("Command", "COMMAND"),
        ("Service", "SERVICE"),
        ("CreatedAt", "CREATED"),
        ("Status", "STATUS"),
        ("Ports", "PORTS"),
    ];
    let widths = FIELDS.map(|(key, title)| {
        rows.iter()
            .map(|row| row[key].as_str().unwrap_or("").len())
            .fold(title.len(), usize::max)
    });
    for row in std::iter::once(None).chain(rows.iter().map(Some)) {
        for (i, (key, label)) in FIELDS.iter().enumerate() {
            let text = row.map_or(*label, |row| row[*key].as_str().unwrap_or(""));
            if i + 1 == FIELDS.len() {
                writeln!(out, "{text}")?;
            } else {
                write!(out, "{text:<width$}  ", width = widths[i])?;
            }
        }
    }
    Ok(())
}

fn logs(rows: &[Value], service: Option<&str>) -> Result<()> {
    let mut containers = Vec::new();
    for row in rows {
        let name = row["Service"]
            .as_str()
            .context("Docker Compose did not identify the service")?;
        if service.is_some_and(|wanted| wanted != name) {
            continue;
        }
        let id = row["ID"]
            .as_str()
            .context("Docker Compose did not identify the container")?;
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Docker did not return a full container ID"
        );
        containers.push((id, row["Name"].as_str().unwrap_or(name)));
    }
    let command = |id: &str| {
        let mut cmd = Command::new("docker");
        cmd.args(["logs", "--follow", "--tail", "512", "--", id]);
        cmd
    };
    if containers.is_empty() {
        println!(
            "No containers for {} in this workspace.",
            service.unwrap_or("this Compose project")
        );
        return Ok(());
    }
    if let [(id, _)] = containers.as_slice() {
        return Err(command(id).exec()).context("Open Docker container logs");
    }
    // The pane supervisor owns the whole process group. Ctrl+C and closing the pane
    // reach all readers, including docker processes waiting for new records.
    std::thread::scope(|scope| {
        let mut streams = Vec::with_capacity(containers.len());
        for (id, name) in containers {
            let mut cmd = command(id);
            streams.push(scope.spawn(move || -> Result<()> {
                let (read, write) = io::pipe()?;
                cmd.stdin(Stdio::null())
                    .stderr(write.try_clone()?)
                    .stdout(write);
                let mut child = cmd
                    .spawn()
                    .with_context(|| format!("Open logs for {name}"))?;
                drop(cmd);
                let copied = copy_logs(read, name);
                if copied.is_err() {
                    let _ = child.kill();
                }
                let status = child.wait()?;
                copied?;
                ensure!(
                    status.success(),
                    "Docker logs for {name} exited with {status}"
                );
                Ok(())
            }));
        }
        for stream in streams {
            stream
                .join()
                .map_err(|_| anyhow::anyhow!("Docker log reader stopped unexpectedly"))??;
        }
        Ok(())
    })
}

fn copy_logs(read: io::PipeReader, name: &str) -> io::Result<()> {
    let mut reader = BufReader::new(read);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let mut out = io::stdout().lock();
        write!(out, "{name} | ")?;
        out.write_all(&line)?;
        if !line.ends_with(b"\n") {
            writeln!(out)?;
        }
        out.flush()?;
    }
}
