//! Run Crit in a terminal owned by the local Rex server. Rex Rune
//! takes the server's stable session and block IDs, even after a window rename.
use super::{OpenMode, viewer};
use crate::{restore, updates};
use anyhow::{Context, Result, ensure};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const BOOKMARK: &str = "rex-session.json";
const WINDOW: &str = "Crit";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Target {
    session_id: String,
    block_id: String,
}

#[derive(Deserialize)]
struct Session {
    session_id: String,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct CreatedWindow {
    #[serde(default)]
    block_ids: Vec<String>,
}

#[derive(Deserialize)]
struct Window {
    #[serde(default)]
    label: String,
    #[serde(default)]
    layers: Vec<Layer>,
}

#[derive(Deserialize)]
struct Layer {
    #[serde(default)]
    blocks: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    block_id: String,
}

pub(super) struct Rex {
    cli: PathBuf,
    socket: PathBuf,
    client: PathBuf,
}

fn local_socket(setting: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(value) = setting.filter(|value| !value.is_empty()) {
        if Path::new(value).is_absolute() {
            return Some(value.into());
        }
        let path = percent_decode_str(value.to_str()?.strip_prefix("unix://")?).collect();
        let path = PathBuf::from(OsString::from_vec(path));
        return path.is_absolute().then_some(path);
    }
    #[cfg(target_os = "macos")]
    let base = PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support");
    #[cfg(not(target_os = "macos"))]
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })));
    Some(base.join("rex/server.sock"))
}

fn tool(name: &str) -> Option<PathBuf> {
    if let Some(path) = updates::locate(name).ok().flatten() {
        return Some(path);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let local_bin = std::env::var_os("XDG_BIN_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|p| p.join(".local/bin")));
    let mut candidates = local_bin
        .map(|p| p.join(name))
        .into_iter()
        .collect::<Vec<_>>();
    if cfg!(target_os = "macos") {
        let bundles: &[&str] = match name {
            "rex" => &[
                "Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex",
                "Rex Beta.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex",
            ],
            "rex-rune" => &["Rex Rune.app/Contents/MacOS/rex-rune"],
            _ => &[],
        };
        for root in home
            .map(|p| p.join("Applications"))
            .into_iter()
            .chain([PathBuf::from("/Applications")])
        {
            candidates.extend(bundles.iter().map(|p| root.join(p)));
        }
    }
    candidates
        .into_iter()
        .find(|p| p.is_file() && updates::executable(p))
}

impl Rex {
    pub(super) fn discover() -> Option<Self> {
        let socket = local_socket(std::env::var_os("REX_SERVER").as_deref())?;
        socket.to_str()?;
        let meta = fs::metadata(&socket).ok()?;
        if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        let desktop = std::env::var_os("SSH_TTY").is_none()
            && std::env::var_os("SSH_CONNECTION").is_none()
            && (cfg!(target_os = "macos")
                || ["DISPLAY", "WAYLAND_DISPLAY"]
                    .iter()
                    .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty())));
        if !desktop {
            return None;
        }
        let client = tool("rex-rune")?;
        let cli = tool("rex")?;
        // A stopped service can leave its old socket on disk.
        std::os::unix::net::UnixStream::connect(&socket).ok()?;
        Some(Self {
            cli,
            socket,
            client,
        })
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.cli);
        cmd.arg("--server")
            .arg(&self.socket)
            .args(["--autostart=false", "--timeout", "3s"]);
        cmd
    }

    fn json<T: DeserializeOwned>(cmd: &mut Command) -> Result<T> {
        let out = cmd.output().context("starting the local Rex CLI")?;
        ensure!(
            out.status.success(),
            "local Rex request failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        serde_json::from_slice(&out.stdout).context("reading the local Rex response")
    }

    fn sessions(&self) -> Result<Vec<Session>> {
        #[derive(Deserialize)]
        struct List {
            #[serde(default)]
            sessions: Vec<Session>,
        }
        Ok(Self::json::<List>(self.command().args(["session", "ls", "--json"]))?.sessions)
    }

    fn live_block(&self, session: &str, saved: Option<&Target>) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct View {
            #[serde(default)]
            windows: Vec<Window>,
        }
        let view: View = Self::json(
            self.command()
                .args(["session", "inspect", session, "--json"]),
        )?;
        let mut blocks = view.windows.iter().flat_map(|window| {
            window
                .layers
                .iter()
                .flat_map(|layer| &layer.blocks)
                .map(move |b| (&window.label, &b.block_id))
        });
        if let Some(saved) = saved.filter(|target| target.session_id == session) {
            return Ok(blocks
                .any(|(_, id)| id == &saved.block_id)
                .then(|| saved.block_id.clone()));
        }
        // A launcher may have stopped after creating the window and before saving its ID.
        let mut candidates = blocks.filter_map(|(label, id)| (label == WINDOW).then_some(id));
        let first = candidates.next().cloned();
        ensure!(
            candidates.next().is_none(),
            "more than one terminal matches the Crit window in Rex"
        );
        Ok(first)
    }

    fn create(&self, label: &str, session: Option<&str>, args: &[OsString]) -> Result<Target> {
        let mut cmd = self.command();
        if let Some(id) = session {
            cmd.args(["window", "new", "--session", id, WINDOW]);
        } else {
            cmd.args(["session", "new", label, "--window", WINDOW]);
        }
        let cwd = std::env::current_dir()
            .or_else(|err| {
                args.windows(2)
                    .find(|pair| pair[0] == "--repo" && Path::new(&pair[1]).is_absolute())
                    .map(|pair| PathBuf::from(&pair[1]))
                    .ok_or(err)
            })
            .context("resolving the starting directory for Rex")?;
        cmd.args(["--json", "--shell=none", "--cwd"])
            .arg(&cwd)
            .args(["--", "/usr/bin/env"]);
        // Session terminals inherit the server's environment. Carry the caller's
        // profile paths without recording arbitrary environment values on the server.
        let mut assignments = Vec::new();
        for key in [
            "HOME",
            "PATH",
            "SHELL",
            "XDG_STATE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "TMPDIR",
            "CODEX_HOME",
            "CODEX_SQLITE_HOME",
            "PI_CODING_AGENT_DIR",
            "PI_CONFIG_FILES",
            "CLAUDE_CONFIG_DIR",
            "GEMINI_CLI_HOME",
            "GEMINI_CLI_SYSTEM_DEFAULTS_PATH",
            "GEMINI_CLI_SYSTEM_SETTINGS_PATH",
            "CRIT_NO_SELF_UPDATE",
        ] {
            match std::env::var_os(key) {
                Some(value) => {
                    let mut pair = OsString::from(key);
                    pair.push("=");
                    pair.push(value);
                    assignments.push(pair);
                }
                None => {
                    cmd.args(["-u", key]);
                }
            }
        }
        // A long-running Rex server may predate the caller's updater opt-outs.
        for key in [
            "DISABLE_AUTOUPDATER",
            "DISABLE_UPDATES",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "OPENCODE_DISABLE_AUTOUPDATE",
        ] {
            if std::env::var(key)
                .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            {
                assignments.push(format!("{key}=1").into());
            }
        }
        // Rex Rune owns its window, so there is no Kitty to route keys for.
        let mut frontend = super::frontend_args(args)?;
        frontend.insert(2, "--no-kitty".into());
        cmd.args(assignments).args(frontend);
        ensure!(
            cmd.get_args().all(|a| a.to_str().is_some()),
            "Rex requires UTF-8 paths and arguments"
        );
        let (session_id, window) = match session {
            Some(id) => (id.to_owned(), Self::json::<CreatedWindow>(&mut cmd)?),
            None => {
                #[derive(Deserialize)]
                struct Created {
                    session_id: String,
                    initial_windows: Vec<CreatedWindow>,
                }
                let created: Created = Self::json(&mut cmd)?;
                (
                    created.session_id,
                    created
                        .initial_windows
                        .into_iter()
                        .next()
                        .context("Rex created no initial window")?,
                )
            }
        };
        Ok(Target {
            session_id,
            block_id: window
                .block_ids
                .into_iter()
                .next()
                .context("Rex created no terminal block")?,
        })
    }

    pub(super) fn open(
        &self,
        state: &Path,
        label: &str,
        args: &[OsString],
        mode: OpenMode,
    ) -> Result<bool> {
        let profile = restore::private_directory(state)?;
        profile
            .lock()
            .context("serializing Rex workspace launches")?;
        if matches!(mode, OpenMode::Auto { .. }) && viewer::active(state)? {
            return Ok(false);
        }
        let bookmark = state.join(BOOKMARK);
        let saved: Option<Target> = restore::open_state_file(&bookmark)?
            .map(|file| serde_json::from_reader(file.take(16 * 1024)))
            .transpose()
            .context("reading the saved Rex terminal ID")?;
        let sessions = self.sessions()?;
        let mut named = sessions.iter().filter(|s| s.label == label);
        let session = if let Some(found) = saved
            .as_ref()
            .and_then(|target| sessions.iter().find(|s| s.session_id == target.session_id))
        {
            Some(found)
        } else {
            let first = named.next();
            ensure!(
                named.next().is_none(),
                "multiple Rex sessions match this Crit profile"
            );
            first
        };
        let id = session.map(|s| s.session_id.as_str());
        let block = id
            .map(|s| self.live_block(s, saved.as_ref()))
            .transpose()?
            .flatten();
        if block.is_some()
            && mode
                == (OpenMode::Auto {
                    start_requested: true,
                })
        {
            return Ok(false);
        }
        let reconnecting = block.is_some();
        let target = match (id, block) {
            (Some(id), Some(block)) => Target {
                session_id: id.to_owned(),
                block_id: block,
            },
            _ => {
                match restore::Store::open_in(state) {
                    Ok(_) => {}
                    Err(e) if mode != OpenMode::Attach && e.is::<restore::Busy>() => {
                        return Ok(false);
                    }
                    Err(e) => {
                        return Err(e.context("cannot start a Rex workspace for this profile"));
                    }
                }
                self.create(label, id, args)?
            }
        };
        if saved.as_ref() != Some(&target) {
            let mut file = tempfile::NamedTempFile::new_in(state)?;
            serde_json::to_writer(&mut file, &target)?;
            file.persist(&bookmark)?;
        }
        let mut client = Command::new(&self.client);
        // Rex Rune's Unix transport uses the suffix literally, including spaces
        // in the default macOS socket path. REX_SERVER URLs are decoded on input.
        let mut endpoint = OsString::from("unix://");
        endpoint.push(&self.socket);
        client.arg("--endpoint").arg(endpoint);
        client.args(["--session", &target.session_id, "--block", &target.block_id]);
        let listener = viewer::Listener::new(state)?;
        drop(profile);
        if reconnecting && !super::on_reconnect(&listener)? {
            return Ok(true);
        }
        listener.run(&mut client)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_absolute_unix_endpoints_are_eligible() {
        let path = Path::new("/tmp/with % and #.sock");
        let uri = "unix:///tmp/with%20%25%20and%20%23.sock";
        assert_eq!(local_socket(Some(OsStr::new(uri))).as_deref(), Some(path));
        assert_eq!(local_socket(Some(path.as_os_str())).as_deref(), Some(path));
        for remote in [
            "https://host",
            "ssh://host/rex.sock",
            "work-server",
            "unix://host/sock",
            "relative/path",
        ] {
            assert!(local_socket(Some(OsStr::new(remote))).is_none());
        }
    }
}
