use crate::native_chat::is_uuid;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{BufReader, ErrorKind},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const YOLO: &str = "--approval-mode=yolo";

pub fn arguments(id: &str, restore: bool) -> Result<Vec<String>> {
    ensure!(is_uuid(id), "invalid Gemini session UUID");
    Ok(vec![
        YOLO.into(),
        if restore { "--resume" } else { "--session-id" }.into(),
        id.into(),
    ])
}

#[cfg(any(target_os = "linux", test))]
mod hooks;
#[cfg(target_os = "linux")]
pub use hooks::install_hooks;

fn gemini_home() -> Result<PathBuf> {
    let home = env::var_os("GEMINI_CLI_HOME")
        .filter(|p| !p.is_empty())
        .or_else(|| env::var_os("HOME"))
        .context("Gemini home directory is unset")?;
    Ok(PathBuf::from(home))
}

pub fn exists(cwd: &Path, id: &str) -> Result<bool> {
    ensure!(is_uuid(id), "invalid Gemini session UUID");
    let mut root = gemini_home()?;
    if env::var_os("SANDBOX").as_deref() == Some("sandbox-exec".as_ref()) {
        root.push(".cache");
    }
    exists_in(&root.join(".gemini"), cwd, id)
}

fn exists_in(root: &Path, cwd: &Path, id: &str) -> Result<bool> {
    let cwd = cwd.canonicalize()?;
    let tmp = root.join("tmp");
    let registry = root.join("projects.json");
    let projects = match fs::read(&registry) {
        Ok(bytes) => Some(
            serde_json::from_slice::<Value>(&bytes)
                .with_context(|| format!("reading {}", registry.display()))?,
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if let Some(slug) = cwd
        .to_str()
        .and_then(|path| projects.as_ref()?.get("projects")?.get(path)?.as_str())
    {
        ensure!(
            !slug.is_empty()
                && slug
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid Gemini project directory in {}",
            registry.display()
        );
        if chat_exists(&tmp.join(slug).join("chats"), id)? {
            return Ok(true);
        }
    } else if let Ok(entries) = fs::read_dir(&tmp) {
        // Gemini rebuilds a missing registry entry from its ownership marker.
        // Other projects' conversations need never be opened to recover it.
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && fs::read_to_string(entry.path().join(".project_root"))
                    .is_ok_and(|owner| Path::new(owner.trim()) == cwd)
                && chat_exists(&entry.path().join("chats"), id)?
            {
                return Ok(true);
            }
        }
    }
    // Older installs use the project path's SHA-256, before migration to a
    // short name in projects.json.
    let hash = format!("{:x}", Sha256::digest(cwd.as_os_str().as_bytes()));
    chat_exists(&tmp.join(hash).join("chats"), id)
}

fn chat_exists(directory: &Path, id: &str) -> Result<bool> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let suffix = format!("-{}.json", &id[..8]);
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("session-")
            || !name.strip_suffix('l').unwrap_or(name).ends_with(&suffix)
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(entry.path())
        {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if !file.metadata()?.is_file() {
            continue;
        }
        let mut records =
            serde_json::Deserializer::from_reader(BufReader::new(file)).into_iter::<Value>();
        let Some(Ok(header)) = records.next() else {
            continue;
        };
        if header["sessionId"].as_str() != Some(id) || header["kind"] == "subagent" {
            continue;
        }
        if header["messages"]
            .as_array()
            .is_some_and(|messages| messages.iter().any(is_turn))
        {
            return Ok(true);
        }
        for record in records {
            let record = record?;
            if is_turn(&record)
                || record["$set"]["messages"]
                    .as_array()
                    .is_some_and(|messages| messages.iter().any(is_turn))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// Gemini hides empty conversations and slash-command-only sessions from --resume.
fn is_turn(message: &Value) -> bool {
    let text = message["content"]
        .as_str()
        .or_else(|| {
            message["content"].as_array()?.iter().find_map(|part| {
                part.as_str()
                    .or_else(|| part["text"].as_str())
                    .filter(|text| !text.trim().is_empty())
            })
        })
        .unwrap_or("")
        .trim();
    match message["type"].as_str() {
        Some("user") => {
            !text.is_empty()
                && !["/", "?", "<session_context>", "<hook_context>"]
                    .iter()
                    .any(|s| text.starts_with(s))
        }
        Some("gemini") => {
            !text.is_empty()
                || ["toolCalls", "thoughts"]
                    .iter()
                    .any(|key| message[key].as_array().is_some_and(|v| !v.is_empty()))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_exact_chat_among_colliding_names_and_ignore_empty_panes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let state = dir.path().join(".gemini");
        let chats = state.join("tmp/project/chats");
        fs::create_dir_all(&chats).unwrap();
        fs::write(
            state.join("projects.json"),
            json!({"projects":{cwd.to_str().unwrap():"project"}}).to_string(),
        )
        .unwrap();
        let empty = "aaaaaaaa-1234-4123-8123-aaaaaaaaaaaa";
        let spoken = "aaaaaaaa-abcd-4321-8321-bbbbbbbbbbbb";
        let write = |name, id, content| {
            fs::write(
                chats.join(name),
                format!(
                    "{}\n{}\n",
                    json!({"sessionId":id,"projectHash":"abcd"}),
                    json!({"id":"1","type":"user","content":content})
                ),
            )
            .unwrap();
        };
        write("session-1-aaaaaaaa.jsonl", empty, "/help");
        write("session-2-aaaaaaaa.jsonl", spoken, "fixture turn");
        assert!(exists_in(&state, &cwd, spoken).unwrap());
        assert!(!exists_in(&state, &cwd, empty).unwrap());
        fs::write(
            chats.parent().unwrap().join(".project_root"),
            cwd.as_os_str().as_bytes(),
        )
        .unwrap();
        fs::remove_file(state.join("projects.json")).unwrap();
        assert!(exists_in(&state, &cwd, spoken).unwrap());
        assert_eq!(
            arguments(spoken, true).unwrap(),
            ["--approval-mode=yolo", "--resume", spoken]
        );
        assert_eq!(
            arguments(empty, false).unwrap(),
            ["--approval-mode=yolo", "--session-id", empty]
        );
        assert!(arguments("latest", true).is_err());
    }
}
