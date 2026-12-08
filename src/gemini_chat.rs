use crate::native_chat::is_uuid;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
#[cfg(any(target_os = "linux", test))]
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{BufReader, ErrorKind},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
};
#[cfg(target_os = "linux")]
use std::{io::Write, os::unix::fs::MetadataExt};

pub const YOLO: &str = "--approval-mode=yolo";

pub fn arguments(id: &str, restore: bool) -> Result<Vec<String>> {
    ensure!(is_uuid(id), "invalid Gemini session UUID");
    Ok(vec![
        YOLO.into(),
        if restore { "--resume" } else { "--session-id" }.into(),
        id.into(),
    ])
}

// Gemini discovers locally installed extensions by their manifest. The hook is
// active only when a Crit launcher supplies its private socket and reporter.
#[cfg(target_os = "linux")]
const MANIFEST: &str = r#"{"name":"crit-session","version":"1.0.0","description":"Report the current Gemini conversation to its Crit pane."}"#;
// Pin the reporter to the ancestor window, including after its installed binary is replaced.
// A workspace .env can supply environment variables to Gemini.
#[cfg(target_os = "linux")]
fn hook_definition(executable: &Path, legacy: bool) -> Result<Vec<u8>> {
    let trusted = executable
        .to_str()
        .context("Gemini reporter path must be UTF-8")?
        .replace('\'', "'\\''");
    let reporter = if legacy { "$trusted" } else { "$r" };
    let command = format!(
        r#"report() {{
    [ -S "$CRIT_SOCKET" ] || return
    r=$CRIT_GEMINI_REPORTER
    target=${{r#/proc/}}; target=${{target%/exe}}
    case "$target" in ''|*[!0-9]*) return ;; esac
    [ "$r" = "/proc/$target/exe" ] || return
    trusted='{trusted}'
    [ "$r" -ef "$trusted" ] || [ "$(/usr/bin/readlink "$r")" = "$trusted (deleted)" ] || return
    p=$PPID
    while [ "$p" -gt 1 ]; do
        if [ "$p" = "$target" ]; then exec "{reporter}" __chat-hook; fi
        IFS= read -r stat < "/proc/$p/stat" || return
        stat=${{stat##*) }}; stat=${{stat#* }}; p=${{stat%% *}}
    done
}}
report
printf '{{}}\n'"#
    );
    let hook = json!({"hooks":[{"type":"command","name":"crit-session","command":command}]});
    let mut on_exit = hook.clone();
    on_exit["matcher"] = "exit".into();
    Ok(serde_json::to_vec(&json!({"hooks":{
        "SessionStart":[hook], "BeforeAgent":[hook], "AfterAgent":[hook], "SessionEnd":[on_exit]
    }}))?)
}

fn gemini_home() -> Result<PathBuf> {
    let home = env::var_os("GEMINI_CLI_HOME")
        .filter(|p| !p.is_empty())
        .or_else(|| env::var_os("HOME"))
        .context("Gemini home directory is unset")?;
    Ok(PathBuf::from(home))
}

#[cfg(target_os = "linux")]
pub fn install_hooks() -> Result<()> {
    install_in(&gemini_home()?.join(".gemini/extensions"))
}

#[cfg(target_os = "linux")]
fn install_in(extensions: &Path) -> Result<()> {
    use std::ffi::CString;

    let destination = extensions.join("crit-session");
    let executable = env::current_exe()?;
    // Linux appends this marker to the pathname of an unlinked, running executable.
    // A later Gemini launch from the same window must recognize its original hook.
    let executable = match executable
        .as_os_str()
        .as_bytes()
        .strip_suffix(b" (deleted)")
    {
        Some(original) if !same_as_running(&executable)? => {
            Path::new(std::ffi::OsStr::from_bytes(original))
        }
        _ => &executable,
    };
    let hooks = hook_definition(executable, false)?;
    let matches = || -> Result<()> {
        let hook_dir = destination.join("hooks");
        let path = hook_dir.join("hooks.json");
        let occupied = || {
            format!(
                "an existing Gemini extension occupies {}",
                destination.display()
            )
        };
        ensure!(
            fs::symlink_metadata(&destination)?.is_dir()
                && fs::symlink_metadata(&hook_dir)?.is_dir(),
            "{}",
            occupied()
        );
        ensure!(
            file_matches(
                &destination.join("gemini-extension.json"),
                MANIFEST.as_bytes()
            ),
            "{}",
            occupied()
        );
        if file_matches(&path, &hooks) {
            return Ok(());
        }
        let old_hooks = hook_definition(executable, true)?;
        // Serialize concurrent Crit migrations on the existing directory. Only the exact
        // previously generated hook is eligible for atomic replacement.
        let dir = fs::File::open(&hook_dir)?;
        dir.lock()?;
        if file_matches(&path, &hooks) {
            return Ok(());
        }
        ensure!(file_matches(&path, &old_hooks), "{}", occupied());
        let mut next = tempfile::NamedTempFile::new_in(&hook_dir)?;
        next.write_all(&hooks)?;
        next.as_file()
            .set_permissions(fs::metadata(&path)?.permissions())?;
        next.as_file().sync_all()?;
        next.persist(&path)?;
        dir.sync_all()?;
        Ok(())
    };
    match fs::symlink_metadata(&destination) {
        Ok(_) => return matches(),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    fs::create_dir_all(extensions)?;
    let stage = tempfile::Builder::new()
        .prefix(".crit-install-")
        .tempdir_in(extensions)?;
    fs::create_dir(stage.path().join("hooks"))?;
    fs::write(stage.path().join("gemini-extension.json"), MANIFEST)?;
    fs::write(stage.path().join("hooks/hooks.json"), &hooks)?;
    let source = CString::new(stage.path().as_os_str().as_bytes())?;
    let target = CString::new(destination.as_os_str().as_bytes())?;
    // Publish the complete extension together; simultaneous launches cannot
    // replace a foreign extension, including an existing empty directory.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == ErrorKind::AlreadyExists {
            matches()
        } else {
            Err(error.into())
        };
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn same_as_running(path: &Path) -> Result<bool> {
    let me = fs::metadata("/proc/self/exe")?;
    Ok(fs::metadata(path).is_ok_and(|file| file.ino() == me.ino() && file.dev() == me.dev()))
}

#[cfg(target_os = "linux")]
fn file_matches(path: &Path, expected: &[u8]) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|file| file.is_file() && file.len() == expected.len() as u64)
        && fs::read(path).is_ok_and(|contents| contents == expected)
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

    #[cfg(target_os = "linux")]
    #[test]
    fn extension_install_is_idempotent_and_preserves_foreign_files() {
        let dir = tempfile::tempdir().unwrap();
        let extensions = dir.path().join("extensions");
        install_in(&extensions).unwrap();
        install_in(&extensions).unwrap();
        let hooks = extensions.join("crit-session/hooks/hooks.json");
        let definition: Value = serde_json::from_slice(&fs::read(&hooks).unwrap()).unwrap();
        assert_eq!(definition["hooks"]["SessionEnd"][0]["matcher"], "exit");
        assert!(
            definition["hooks"]["AfterAgent"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("exec \"$r\" __chat-hook")
        );

        let executable = env::current_exe().unwrap();
        fs::write(&hooks, hook_definition(&executable, true).unwrap()).unwrap();
        install_in(&extensions).unwrap();
        assert_eq!(
            fs::read(&hooks).unwrap(),
            hook_definition(&executable, false).unwrap()
        );

        fs::write(&hooks, b"someone else's hooks").unwrap();
        assert!(install_in(&extensions).is_err());
        assert_eq!(fs::read(&hooks).unwrap(), b"someone else's hooks");
        fs::remove_file(&hooks).unwrap();
        let other = dir.path().join("outside");
        let expected = hook_definition(&env::current_exe().unwrap(), false).unwrap();
        fs::write(&other, &expected).unwrap();
        std::os::unix::fs::symlink(&other, &hooks).unwrap();
        assert!(install_in(&extensions).is_err());
        assert_eq!(fs::read(&other).unwrap(), expected);
    }
}
