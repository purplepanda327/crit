// Frozen pre-updater installer from c142800. Its Linux syscall is spelled directly
// so the same unchanged no-replace operation links against static musl.
#[cfg(target_os = "linux")]
use anyhow::ensure;
use anyhow::{Context, Result};
use serde_json::json;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::{
    env, fs,
    io::{ErrorKind, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
};

// Gemini discovers locally installed extensions by their manifest. The hook is
// active only when a Crit launcher supplies its private socket and reporter.
pub(super) const MANIFEST: &str = r#"{"name":"crit-session","version":"1.0.0","description":"Report the current Gemini conversation to its Crit pane."}"#;
// Pin the reporter to the ancestor window, including after its installed binary is replaced.
// A workspace .env can supply environment variables to Gemini.
pub(super) fn hook_definition(executable: &Path, legacy: bool) -> Result<Vec<u8>> {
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

#[cfg(target_os = "linux")]
pub(super) fn install_in(extensions: &Path) -> Result<()> {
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
        libc::syscall(
            libc::SYS_renameat2,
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
