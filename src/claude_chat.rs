//! Claude Code publishes the session currently open in each process in
//! `sessions/<pid>.json`. The process start time distinguishes a live entry from one
//! left behind after a crash. Only the UUID and the existence of its transcript matter.
use crate::native_chat::is_uuid;
#[cfg(target_os = "linux")]
use crate::terminal::process_start;
use anyhow::{Result, ensure};
#[cfg(any(target_os = "linux", test))]
use serde::Deserialize;
#[cfg(any(target_os = "linux", test))]
use std::{
    ffi::OsStr,
    fs, io,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const BYPASS: &str = "--dangerously-skip-permissions";

pub fn args(resume: Option<&str>) -> Result<Vec<String>> {
    let mut args = vec![BYPASS.into()];
    if let Some(id) = resume {
        ensure!(is_uuid(id), "invalid Claude Code session UUID");
        args.extend(["--resume".into(), id.into()]);
    }
    Ok(args)
}

/// Inline settings are local to this launch. The fixed reporter executable belongs to
/// the Crit window and remains valid even across an on-disk Crit upgrade.
#[cfg(target_os = "linux")]
pub fn hook_args(window: u32) -> [String; 2] {
    let group = serde_json::json!({"hooks":[{
        "type":"command", "command":format!("/proc/{window}/exe __claude-checkpoint"), "async":true
    }]});
    [
        "--settings".into(),
        serde_json::json!({"hooks":{
            "SessionStart":[&group], "UserPromptSubmit":[&group], "Stop":[&group]
        }})
        .to_string(),
    ]
}

#[cfg(any(target_os = "linux", test))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    pid: u32,
    proc_start: String,
    session_id: String,
    cwd: String,
}

/// Outer None means unavailable evidence. An identified session which Claude has not
/// saved yet clears the previous chat after an in-pane /clear or /resume.
#[cfg(target_os = "linux")]
pub fn active(pid: u32) -> Option<Option<String>> {
    let process = PathBuf::from(format!("/proc/{pid}"));
    let environment = fs::read(process.join("environ")).ok()?;
    let variable = |key: &[u8]| {
        environment.split(|&byte| byte == 0).find_map(|entry| {
            let raw = entry.strip_prefix(key)?.strip_prefix(b"=")?;
            (!raw.is_empty()).then(|| OsStr::from_bytes(raw))
        })
    };
    let configured = variable(b"CLAUDE_CONFIG_DIR").map(Path::new);
    let root = configured
        .map(Path::to_owned)
        .or_else(|| Some(Path::new(variable(b"HOME")?).join(".claude")))?;
    let root = if root.is_absolute() {
        root
    } else {
        fs::read_link(process.join("cwd")).ok()?.join(root)
    };
    let project_name = configured.and_then(|_| variable(b"CLAUDE_CODE_PROJECT_DIR_NAME"));
    active_in(&root, project_name, pid, process_start(pid).ok()?)
}

#[cfg(any(target_os = "linux", test))]
fn active_in(
    root: &Path,
    project_name: Option<&OsStr>,
    pid: u32,
    start: u64,
) -> Option<Option<String>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(root.join("sessions").join(format!("{pid}.json")))
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 65536 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes).ok()?;
    let record: Registration = serde_json::from_slice(&bytes).ok()?;
    if record.pid != pid
        || record.proc_start.parse::<u64>().ok()? != start
        || !is_uuid(&record.session_id)
    {
        return None;
    }
    let projects = root.join("projects");
    let transcript = format!("{}.jsonl", record.session_id);
    let directory = project_name
        .filter(|name| {
            let bytes = name.as_bytes();
            bytes.len() <= 64
                && !bytes.is_empty()
                && bytes
                    .iter()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        })
        .map(PathBuf::from)
        .or_else(|| {
            // Claude normalizes each JS UTF-16 code unit. Long names have a version-specific
            // hash suffix; the UUID lookup below covers those along with cross-worktree resumes.
            let mut name = String::new();
            for unit in record.cwd.encode_utf16() {
                if name.len() == 200 {
                    return None;
                }
                let letter = u8::try_from(unit)
                    .ok()
                    .filter(|c| c.is_ascii_alphanumeric());
                name.push(char::from(letter.unwrap_or(b'-')));
            }
            Some(name.into())
        });
    if let Some(dir) = &directory
        && has_transcript(&projects.join(dir).join(&transcript)).ok()?
    {
        return Some(Some(record.session_id));
    }
    let dirs = match fs::read_dir(&projects) {
        Ok(dirs) => dirs,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    for entry in dirs {
        let entry = entry.ok()?;
        if directory
            .as_deref()
            .is_some_and(|dir| dir == Path::new(&entry.file_name()))
        {
            continue;
        }
        if has_transcript(&entry.path().join(&transcript)).ok()? {
            return Some(Some(record.session_id));
        }
    }
    Some(None)
}

#[cfg(any(target_os = "linux", test))]
fn has_transcript(path: &Path) -> io::Result<bool> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.is_file() && meta.len() > 0),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const A: &str = "13a4bd52-d747-4e6f-af45-aa09f9201c92";
    const B: &str = "6e14ccf4-c99e-48d6-b5d0-d3eb34cfb9b8";

    #[test]
    fn claude_opens_only_the_requested_uuid() {
        assert_eq!(args(None).unwrap(), ["--dangerously-skip-permissions"]);
        assert_eq!(
            args(Some(B)).unwrap(),
            ["--dangerously-skip-permissions", "--resume", B]
        );
        for bad in ["latest", "--continue", "/tmp/messages.jsonl", ""] {
            assert!(args(Some(bad)).is_err());
        }
    }

    #[test]
    fn claude_uses_the_registered_process_and_its_persisted_chat() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("sessions")).unwrap();
        let track =
            |pid: u32, start: u64, id: &str| {
                fs::write(root.join(format!("sessions/{pid}.json")), json!({
                "pid": pid, "procStart": start.to_string(), "sessionId": id, "cwd": "/same/repo"
            }).to_string()).unwrap();
            };
        fs::create_dir_all(root.join("projects/-same-repo")).unwrap();
        fs::write(
            root.join(format!("projects/-same-repo/{A}.jsonl")),
            "fixture\n",
        )
        .unwrap();
        track(11, 91, A);
        track(12, 92, B);
        assert_eq!(active_in(root, None, 11, 91), Some(Some(A.into())));
        assert_eq!(active_in(root, None, 12, 92), Some(None));
        assert_eq!(active_in(root, None, 11, 92), None);

        // A new chat in the first process and a cross-worktree /resume in the second.
        track(11, 91, B);
        track(12, 92, A);
        assert_eq!(active_in(root, None, 11, 91), Some(None));
        assert_eq!(
            active_in(root, Some("custom".as_ref()), 12, 92),
            Some(Some(A.into()))
        );
        fs::create_dir_all(root.join("projects/custom")).unwrap();
        let custom = root.join(format!("projects/custom/{B}.jsonl"));
        fs::write(&custom, "").unwrap();
        assert_eq!(active_in(root, Some("custom".as_ref()), 11, 91), Some(None));
        fs::write(custom, "fixture\n").unwrap();
        assert_eq!(
            active_in(root, Some("custom".as_ref()), 11, 91),
            Some(Some(B.into()))
        );
    }
}
