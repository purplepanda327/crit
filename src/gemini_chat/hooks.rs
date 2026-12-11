use anyhow::{Result, ensure};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, symlink},
    },
    path::{Path, PathBuf},
};

// Old windows check the original crit-session manifest and hooks byte-for-byte
// on every launch. Each protocol has its own extension and reporter variable.
const NAME: &str = "crit-session-v2";
const MANIFEST: &str = r#"{"name":"crit-session-v2","version":"2.0.0","description":"Report the current Gemini conversation to its Crit pane."}"#;

// The extension belongs to a Gemini profile, so its directory stays the same as
// individual Crit releases come and go. Encode arbitrary Unix path bytes as
// literal printf data. The final dot preserves trailing newlines in shell output.
fn hook_definition(directory: &Path) -> Vec<u8> {
    use std::fmt::Write;
    let mut escaped = String::new();
    for &byte in directory.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/._- ".contains(&byte) {
            escaped.push(char::from(byte));
        } else {
            write!(escaped, "\\0{byte:03o}").unwrap();
        }
    }
    // A pinned pathname may now name another inode. Check the live process
    // against the registration before following that process's executable.
    let command = format!(
        r#"report() {{
    [ -S "$CRIT_SOCKET" ] && [ -z "$CRIT_GEMINI_REPORTER" ] || return
    r=$CRIT_GEMINI_REPORTER_V2
    target=${{r#/proc/}}; target=${{target%/exe}}
    case "$target" in ''|*[!0-9]*) return ;; esac
    [ "$r" = "/proc/$target/exe" ] || return
    key=$CRIT_GEMINI_REPORTER_KEY
    case "$key" in ''|*[!0-9a-f-]*) return ;; esac
    pins=$(printf '%b.' '{escaped}'); pins=${{pins%.}}
    pin="$pins/.crit-reporter-$key"
    [ -L "$pin" ] || return
    system_tool() {{ PATH=/usr/bin:/bin:/run/current-system/sw/bin command "$@"; }}
    id=$(system_tool stat -Lc '%d-%i' "$r") || return
    [ "$id" = "${{key%-*}}" ] || return
    if [ ! "$r" -ef "$pin" ]; then
        actual=$(system_tool readlink -n "$r" && printf .) || return
        [ ! "$r" -ef "${{actual%.}}" ] && [ "$actual" = "$(system_tool readlink -n "$pin" && printf ' (deleted).')" ] || return
    fi
    p=$PPID
    while [ "$p" -gt 1 ]; do
        if [ "$p" = "$target" ]; then exec "$r" __chat-hook; fi
        IFS= read -r stat < "/proc/$p/stat" || return
        stat=${{stat##*) }}; stat=${{stat#* }}; p=${{stat%% *}}
    done
}}
report
printf '{{}}\n'"#
    );
    let hook = json!({"hooks":[{"type":"command","name":NAME,"command":command}]});
    let mut on_exit = hook.clone();
    on_exit["matcher"] = "exit".into();
    json!({"hooks":{
        "SessionStart":[hook], "BeforeAgent":[hook], "AfterAgent":[hook], "SessionEnd":[on_exit]
    }})
    .to_string()
    .into_bytes()
}

struct Reporter {
    executable: PathBuf,
    key: String,
}

impl Reporter {
    fn new(executable: PathBuf, file: &fs::Metadata) -> Self {
        let hash = Sha256::digest(executable.as_os_str().as_bytes());
        let key = format!("{}-{}-{hash:x}", file.dev(), file.ino());
        Self { executable, key }
    }

    // A workspace .env can name a reporter, but only Crit can register the
    // corresponding live executable in its installed hook directory.
    fn register(&self, hooks: &Path) -> Result<()> {
        let pin = hooks.join(format!(".crit-reporter-{}", self.key));
        let matches = || fs::read_link(&pin).ok().as_ref() == Some(&self.executable);
        if matches() {
            return Ok(());
        }
        match symlink(&self.executable, &pin) {
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                ensure!(matches(), "an existing file occupies {}", pin.display());
            }
            result => result?,
        }
        Ok(())
    }
}

fn file_matches(path: &Path, expected: &[u8]) -> bool {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let Ok(file) = file else {
        return false;
    };
    let mut contents = Vec::new();
    file.metadata()
        .is_ok_and(|m| m.is_file() && m.len() == expected.len() as u64)
        && file
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut contents)
            .is_ok()
        && contents == expected
}

fn register_existing(destination: &Path, hooks: &[u8], reporter: &Reporter) -> Result<()> {
    let directory = destination.join("hooks");
    ensure!(
        fs::symlink_metadata(destination)?.is_dir()
            && fs::symlink_metadata(&directory).is_ok_and(|file| file.is_dir())
            && file_matches(
                &destination.join("gemini-extension.json"),
                MANIFEST.as_bytes()
            )
            && file_matches(&directory.join("hooks.json"), hooks),
        "an existing Gemini extension occupies {}",
        destination.display()
    );
    reporter.register(&directory)
}

#[cfg(target_os = "linux")]
pub fn install_hooks() -> Result<String> {
    use std::ffi::OsStr;
    let mut executable = std::env::current_exe()?;
    let running = fs::metadata("/proc/self/exe")?;
    // The marker can also be part of a real filename.
    if let Some(path) = executable
        .as_os_str()
        .as_bytes()
        .strip_suffix(b" (deleted)")
        && !fs::metadata(&executable)
            .is_ok_and(|f| (f.dev(), f.ino()) == (running.dev(), running.ino()))
    {
        executable = PathBuf::from(OsStr::from_bytes(path));
    }
    let reporter = Reporter::new(executable, &running);
    install_in(&super::gemini_home()?.join(".gemini/extensions"), &reporter)?;
    Ok(reporter.key)
}

#[cfg(any(target_os = "linux", all(test, target_os = "macos")))]
fn install_in(extensions: &Path, reporter: &Reporter) -> Result<()> {
    use std::{ffi::CString, os::unix::fs::PermissionsExt};
    fs::create_dir_all(extensions)?;
    let extensions = extensions.canonicalize()?;
    let destination = extensions.join(NAME);
    let hooks = hook_definition(&destination.join("hooks"));
    let existing = || register_existing(&destination, &hooks, reporter);
    match fs::symlink_metadata(&destination) {
        Ok(_) => return existing(),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let stage = tempfile::Builder::new()
        .prefix(".crit-install-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&extensions)?;
    let hook_dir = stage.path().join("hooks");
    fs::create_dir(&hook_dir)?;
    reporter.register(&hook_dir)?;
    fs::write(stage.path().join("gemini-extension.json"), MANIFEST)?;
    fs::write(hook_dir.join("hooks.json"), &hooks)?;
    let source = CString::new(stage.path().as_os_str().as_bytes())?;
    let target = CString::new(destination.as_os_str().as_bytes())?;
    // Publish the complete extension together, without replacing even an empty directory.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(all(test, target_os = "macos"))]
    let result = unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == ErrorKind::AlreadyExists {
        existing()
    } else {
        Err(err.into())
    }
}

#[cfg(test)]
mod tests;
