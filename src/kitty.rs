//! Outer-Kitty key routing. Write lifecycle sequences to the real terminal,
//! never to a session PTY. F12 handling and the native-mode boolean live in the UI.
//!
//! Protocol: https://sw.kovidgoyal.net/kitty/mapping/#conditional-mappings-depending-on-the-state-of-the-focused-window
//! Key encoding: https://sw.kovidgoyal.net/kitty/keyboard-protocol/

use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

const INTEGRATION: &[u8] = include_bytes!("../integrations/kitty.conf");
const MANAGED_HEADER: &[u8] = b"# Managed by Crit. Do not edit.\n";

/// Kitty window control is separate from CSI-u keyboard input, which Ghostty also supports.
pub fn is_outer_terminal() -> bool {
    let term = env::var("TERM").unwrap_or_default();
    let program = env::var("TERM_PROGRAM").unwrap_or_default();
    routes_window_commands(&term, &program, env::var_os("KITTY_WINDOW_ID").is_some())
}

fn routes_window_commands(term: &str, program: &str, kitty_window: bool) -> bool {
    if program.eq_ignore_ascii_case("ghostty") {
        return false;
    }
    match term {
        "xterm-kitty" => true,
        "xterm-256color" => program == "kitty" || (program.is_empty() && kitty_window),
        _ => false,
    }
}

/// Activate Crit shortcuts in this terminal, without changing desktop styling.
pub fn enter(writer: &mut impl Write) -> io::Result<()> {
    // Base64: "1" = MQ==, "crit" = Y3JpdA==.
    writer.write_all(
        b"\x1b]1337;SetUserVar=crit_active=MQ==\x07\x1b]1337;SetUserVar=crit_keys=Y3JpdA==\x07",
    )?;
    spacing(writer, false)?;
    writer.flush()
}

/// Persistently switch the outer window to native Kitty or Crit shortcuts.
/// The active marker is intentionally untouched, so F12 can always switch back.
pub fn set_native(writer: &mut impl Write, native: bool) -> io::Result<()> {
    writer.write_all(if native {
        // Base64: "native" = bmF0aXZl.
        b"\x1b]1337;SetUserVar=crit_keys=bmF0aXZl\x07"
    } else {
        b"\x1b]1337;SetUserVar=crit_keys=Y3JpdA==\x07"
    })?;
    writer.flush()
}

/// `set_native` for the windows showing a workspace that runs in tmux, which hands on what is
/// wrapped for it. A window opened later gets the saved mode from its launcher.
pub fn set_native_through_tmux(writer: &mut impl Write, native: bool) -> io::Result<()> {
    let mut sequence = Vec::new();
    set_native(&mut sequence, native)?;
    writer.write_all(b"\x1bPtmux;")?;
    for byte in sequence {
        if byte == b'\x1b' {
            writer.write_all(b"\x1b")?;
        }
        writer.write_all(&[byte])?;
    }
    writer.write_all(b"\x1b\\")?;
    writer.flush()
}

/// Restore configured spacing and normal Kitty routing.
pub fn leave(writer: &mut impl Write) -> io::Result<()> {
    writer.write_all(b"\x1b]1337;SetUserVar=crit_keys\x07\x1b]1337;SetUserVar=crit_active\x07")?;
    spacing(writer, true)?;
    writer.flush()
}

fn spacing(writer: &mut impl Write, restore: bool) -> io::Result<()> {
    // Per-window only. Never change Kitty's configured spacing or other windows.
    let value = if restore { "null" } else { "0" };
    write!(
        writer,
        "\x1bP@kitty-cmd{{\"cmd\":\"set-spacing\",\"version\":[0,26,0],\"no_response\":true,\"payload\":{{\"match_window\":\"state:self\",\"settings\":{{\"padding-top\":{value},\"padding-bottom\":{value},\"padding-left\":{value},\"padding-right\":{value},\"margin-top\":{value},\"margin-bottom\":{value},\"margin-left\":{value},\"margin-right\":{value}}}}}}}\x1b\\"
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WindowColors {
    pub foreground: [u8; 3],
    pub background: [u8; 3],
}

fn rgb(value: &str) -> Option<[u8; 3]> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [_, red, green, blue] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    Some([red, green, blue])
}

/// Use the colors of the outer renderer without consuming keyboard input from its TTY.
pub fn window_colors() -> Option<WindowColors> {
    if let (Ok(fg), Ok(bg)) = (env::var("CRIT_DESKTOP_FG"), env::var("CRIT_DESKTOP_BG")) {
        return Some(WindowColors {
            foreground: rgb(&fg)?,
            background: rgb(&bg)?,
        });
    }
    #[cfg(target_os = "macos")]
    if crate::ghostty::is_outer_terminal() {
        return crate::ghostty::cached_colors();
    }
    if let (Ok(id), Ok(socket)) = (env::var("KITTY_WINDOW_ID"), env::var("KITTY_LISTEN_ON"))
        && let Ok(id) = id.parse()
        && let Ok(colors) = query_window_colors(&socket, id)
    {
        return Some(colors);
    }
    let term = env::var("TERM").unwrap_or_default();
    if (env::var_os("KITTY_WINDOW_ID").is_some() || term == "xterm-kitty")
        && let Ok(directory) = config_directory(
            env::var_os("KITTY_CONFIG_DIRECTORY").as_deref(),
            env::var_os("XDG_CONFIG_HOME").as_deref(),
            env::var_os("HOME").as_deref(),
        )
        && let Some(colors) = configured_colors(&directory.join("kitty.conf"))
    {
        return Some(colors);
    }
    // Workbox launches Alacritty outside the work home and puts tmux between
    // it and Crit. Its installed terminal profile mirrors the renderer's colors.
    if !term.starts_with("alacritty") && !term.starts_with("tmux") {
        return None;
    }
    let path = crate::settings::Settings::path()
        .ok()?
        .with_file_name("alacritty.toml");
    let bytes = read_optional(&path).ok()??;
    let config: toml::Value = toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
    let primary = config.get("colors")?.get("primary")?;
    Some(WindowColors {
        foreground: rgb(primary.get("foreground")?.as_str()?)?,
        background: rgb(primary.get("background")?.as_str()?)?,
    })
}

/// Remote control may be unavailable across an attached session. Follow ordinary
/// Kitty theme includes in declaration order without running config generators.
fn configured_colors(path: &Path) -> Option<WindowColors> {
    let mut colors = [None; 2];
    let mut seen = HashSet::new();
    let mut remaining = 2 * 1024 * 1024;
    read_theme(path, &mut colors, &mut seen, &mut remaining).ok()?;
    Some(WindowColors {
        foreground: colors[0]?,
        background: colors[1]?,
    })
}

fn read_theme(
    path: &Path,
    colors: &mut [Option<[u8; 3]>; 2],
    seen: &mut HashSet<PathBuf>,
    remaining: &mut u64,
) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let real = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !seen.insert(real) {
        return Ok(());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if seen.len() > 32 || !file.metadata()?.is_file() {
        return Err(io::Error::other("unsupported theme include"));
    }
    let mut contents = String::new();
    let n = file.take(*remaining + 1).read_to_string(&mut contents)?;
    *remaining = remaining
        .checked_sub(n as u64)
        .ok_or_else(|| io::Error::other("theme too large"))?;
    for line in contents.lines() {
        let Some((key, value)) = line.trim().split_once(char::is_whitespace) else {
            continue;
        };
        let value = value.trim();
        match key {
            "foreground" => colors[0] = rgb(value),
            "background" => colors[1] = rgb(value),
            "include" if !value.contains('$') => {
                let include = if let Some(suffix) = value.strip_prefix("~/") {
                    env::var_os("HOME")
                        .map(PathBuf::from)
                        .map(|home| home.join(suffix))
                } else {
                    path.parent().map(|parent| parent.join(value))
                };
                if let Some(include) = include {
                    read_theme(&include, colors, seen, remaining)?;
                }
            }
            // These can override either color. Later explicit colors remain usable.
            "include" | "globinclude" | "envinclude" | "geninclude" => *colors = [None; 2],
            _ => {}
        }
    }
    Ok(())
}

fn color_socket_address(socket: &str) -> Result<SocketAddr> {
    if let Some(_name) = socket.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        return Ok(SocketAddr::from_abstract_name(_name)?);
        #[cfg(not(target_os = "linux"))]
        bail!("Abstract Kitty sockets are unavailable on macOS; use a filesystem socket");
    }
    Ok(SocketAddr::from_pathname(socket)?)
}

fn query_window_colors(socket: &str, window: u64) -> Result<WindowColors> {
    let socket = socket
        .strip_prefix("unix:")
        .context("not a Unix Kitty socket")?;
    let address = color_socket_address(socket)?;
    let mut stream = UnixStream::connect_addr(&address)?;
    let deadline = Instant::now() + Duration::from_millis(150);
    stream.set_write_timeout(Some(Duration::from_millis(150)))?;
    write!(
        stream,
        "\x1bP@kitty-cmd{{\"cmd\":\"get-colors\",\"version\":[0,26,0],\"payload\":{{\"match\":\"id:{window}\"}}}}\x1b\\"
    )?;
    let mut reply = Vec::with_capacity(8192);
    let mut buffer = [0; 4096];
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .context("Kitty color query timed out")?;
        stream.set_read_timeout(Some(remaining))?;
        let count = stream.read(&mut buffer)?;
        anyhow::ensure!(count != 0, "incomplete Kitty color response");
        anyhow::ensure!(
            reply.len() + count <= 16 * 1024,
            "Kitty color response too large"
        );
        reply.extend_from_slice(&buffer[..count]);
        if reply.ends_with(b"\x1b\\") {
            break;
        }
    }
    let json = reply
        .strip_prefix(b"\x1bP@kitty-cmd")
        .and_then(|bytes| bytes.strip_suffix(b"\x1b\\"))
        .context("invalid Kitty color response")?;
    #[derive(serde::Deserialize)]
    struct Colors {
        data: String,
    }
    let colors: Colors = serde_json::from_slice(json)?;
    let mut foreground = None;
    let mut background = None;
    for line in colors.data.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("foreground") => foreground = fields.next().and_then(rgb),
            Some("background") => background = fields.next().and_then(rgb),
            _ => {}
        }
        if let (Some(foreground), Some(background)) = (foreground, background) {
            return Ok(WindowColors {
                foreground,
                background,
            });
        }
    }
    bail!("Kitty did not report valid default colors")
}

/// Install the managed include, preserving the user's other configuration.
/// This does not reload Kitty or enable remote control.
pub fn install() -> Result<PathBuf> {
    let directory = config_directory(
        env::var_os("KITTY_CONFIG_DIRECTORY").as_deref(),
        env::var_os("XDG_CONFIG_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )?;
    install_in(&directory)
}

/// tmux cannot ask Kitty for the keys plain terminal input loses, such as Shift+Enter, so the
/// installed file has to send them. One from an older build is brought up to date first.
pub fn maps_keys_for_tmux() -> bool {
    let Some(pid) = env::var("KITTY_PID")
        .ok()
        .and_then(|pid| pid.parse::<i32>().ok())
    else {
        return false;
    };
    let Ok(directory) = config_directory(
        env::var_os("KITTY_CONFIG_DIRECTORY").as_deref(),
        env::var_os("XDG_CONFIG_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    ) else {
        return false;
    };
    match refresh_in(&directory) {
        Ok(Some(changed)) => {
            if changed {
                reload(pid);
            }
            true
        }
        _ => false,
    }
}

/// Whether the file that `crit setup kitty` installed had to change, or `None` without one.
fn refresh_in(directory: &Path) -> Result<Option<bool>> {
    let managed = read_optional(&directory.join("crit.conf"))?;
    let Some(managed) = managed.filter(|bytes| bytes.starts_with(MANAGED_HEADER)) else {
        return Ok(None);
    };
    let config = read_optional(&directory.join("kitty.conf"))?.unwrap_or_default();
    if !has_include(&config) {
        return Ok(None);
    }
    let changed = managed != INTEGRATION;
    if changed {
        install_in(directory)?;
    }
    Ok(Some(changed))
}

/// Kitty rereads its configuration on SIGUSR1, which would end another program.
fn reload(pid: i32) {
    let name = std::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output();
    if name.is_ok_and(|out| out.stdout.trim_ascii().ends_with(b"kitty")) {
        // SAFETY: a signal to the terminal this process runs in, checked above.
        unsafe { libc::kill(pid, libc::SIGUSR1) };
    }
}

/// The directory Kitty reads. `KITTY_CONFIG_DIRECTORY` always wins; otherwise the first of
/// `$XDG_CONFIG_HOME/kitty` and `~/.config/kitty` holding a `kitty.conf`, so a fresh XDG
/// directory cannot shadow the user's real configuration. With neither, `$XDG_CONFIG_HOME/kitty`
/// if set, else `~/.config/kitty`.
fn config_directory(
    kitty_env: Option<&OsStr>,
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf> {
    if let Some(directory) = kitty_env.filter(|value| !value.is_empty()) {
        return std::path::absolute(directory).with_context(|| {
            format!(
                "Resolving KITTY_CONFIG_DIRECTORY {}",
                Path::new(directory).display()
            )
        });
    }
    let xdg = xdg.filter(|value| !value.is_empty()).map(Path::new);
    let home = home.filter(|value| !value.is_empty()).map(Path::new);
    let existing = [
        xdg.filter(|root| root.is_absolute())
            .map(|root| root.join("kitty")),
        home.map(|home| home.join(".config/kitty")),
    ]
    .into_iter()
    .flatten()
    .find(|directory| directory.join("kitty.conf").exists());
    if let Some(directory) = existing {
        return Ok(directory);
    }
    if let Some(root) = xdg {
        if !root.is_absolute() {
            bail!("XDG_CONFIG_HOME must be an absolute path");
        }
        return Ok(root.join("kitty"));
    }
    let home =
        home.context("Neither XDG_CONFIG_HOME nor HOME is set; cannot locate Kitty configuration")?;
    Ok(home.join(".config/kitty"))
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Reading {}", path.display())),
    };
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "Kitty configuration {} must be a regular file",
        path.display()
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("Reading {}", path.display()))?;
    Ok(Some(bytes))
}

fn has_include(config: &[u8]) -> bool {
    let mut lines = config.split(|byte| *byte == b'\n').peekable();
    while let Some(line) = lines.next() {
        // Kitty joins a following line beginning with '\\' onto this line.
        // Such a physical line alone is not an include of crit.conf.
        if lines
            .peek()
            .is_some_and(|next| next.trim_ascii_start().starts_with(b"\\"))
        {
            continue;
        }
        let line = line.trim_ascii();
        if let Some(value) = line.strip_prefix(b"include")
            && value.first().is_some_and(u8::is_ascii_whitespace)
            && matches!(value.trim_ascii(), b"crit.conf" | b"./crit.conf")
        {
            return true;
        }
    }
    false
}

fn install_in(directory: &Path) -> Result<PathBuf> {
    install_include(
        directory,
        "kitty.conf",
        INTEGRATION,
        b"include crit.conf",
        has_include,
    )
}

pub(crate) fn install_include(
    directory: &Path,
    config_name: &str,
    integration: &[u8],
    include_line: &[u8],
    has_include: impl Fn(&[u8]) -> bool,
) -> Result<PathBuf> {
    let managed_path = directory.join("crit.conf");
    let config_path = directory.join(config_name);
    fs::create_dir_all(directory).with_context(|| format!("Creating {}", directory.display()))?;
    let config_directory = fs::File::open(directory)?;
    config_directory
        .lock()
        .context("Locking terminal configuration directory")?;

    // Refuse symlinks as well as non-managed files: installing Crit must never
    // replace or follow a user's unrelated crit.conf to some other location.
    match fs::symlink_metadata(&managed_path) {
        Ok(metadata) if !metadata.is_file() => {
            bail!(
                "Refusing to replace non-regular file {}",
                managed_path.display()
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("Inspecting {}", managed_path.display()));
        }
    }
    let previous = read_optional(&managed_path)?;
    if previous
        .as_deref()
        .is_some_and(|bytes| !bytes.starts_with(MANAGED_HEADER))
    {
        bail!("Refusing to replace non-managed {}", managed_path.display());
    }
    let config = read_optional(&config_path)?.unwrap_or_default();
    let needs_include = !has_include(&config);

    if previous.as_deref() != Some(integration) {
        let mut pending = tempfile::NamedTempFile::new_in(directory)?;
        pending.write_all(integration)?;
        if previous.is_none() {
            pending.persist_noclobber(&managed_path)
        } else {
            pending.persist(&managed_path)
        }
        .with_context(|| format!("Writing {}", managed_path.display()))?;
    }
    if needs_include {
        // Append, rather than rewriting, so existing bytes, permissions and
        // symlinks to the user's kitty.conf are preserved.
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&config_path)
            .with_context(|| format!("Opening {} for the Crit include", config_path.display()))?;
        use std::os::unix::fs::MetadataExt;
        let config_meta = file.metadata()?;
        let managed_meta = fs::metadata(&managed_path)?;
        anyhow::ensure!(
            (config_meta.dev(), config_meta.ino()) != (managed_meta.dev(), managed_meta.ino()),
            "Terminal configuration {} would include itself",
            config_path.display()
        );
        let newline: &[u8] = if config.windows(2).any(|pair| pair == b"\r\n") {
            b"\r\n"
        } else {
            b"\n"
        };
        if !config.is_empty() && !config.ends_with(b"\n") {
            file.write_all(newline)?;
        }
        file.write_all(include_line)?;
        file.write_all(newline)?;
        file.flush()?;
    }
    Ok(managed_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_change_reaches_kitty_through_tmux() {
        let mut direct = Vec::new();
        set_native(&mut direct, true).unwrap();
        let mut wrapped = Vec::new();
        set_native_through_tmux(&mut wrapped, true).unwrap();
        let inner = wrapped
            .strip_prefix(b"\x1bPtmux;")
            .and_then(|rest| rest.strip_suffix(b"\x1b\\"))
            .unwrap();
        let text = String::from_utf8(inner.to_vec()).unwrap();
        assert_eq!(text.replace("\x1b\x1b", "\x1b").into_bytes(), direct);
        assert_eq!(text.matches('\x1b').count(), 2);
    }

    #[test]
    fn only_an_installed_file_is_brought_up_to_date() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join("crit.conf");
        let config = dir.path().join("kitty.conf");
        fs::write(&config, "font_size 11\n").unwrap();
        assert_eq!(refresh_in(dir.path()).unwrap(), None);
        assert!(!managed.exists());
        install_in(dir.path()).unwrap();
        assert_eq!(refresh_in(dir.path()).unwrap(), Some(false));
        fs::write(&managed, [MANAGED_HEADER, b"map f1 no_op\n"].concat()).unwrap();
        assert_eq!(refresh_in(dir.path()).unwrap(), Some(true));
        assert_eq!(fs::read(&managed).unwrap(), INTEGRATION);
        // Without the include Kitty never reads it, and another file is the user's own.
        fs::write(&config, "font_size 11\n").unwrap();
        assert_eq!(refresh_in(dir.path()).unwrap(), None);
        fs::write(&config, "include crit.conf\n").unwrap();
        fs::write(&managed, "map f1 no_op\n").unwrap();
        assert_eq!(refresh_in(dir.path()).unwrap(), None);
        assert_eq!(fs::read_to_string(&managed).unwrap(), "map f1 no_op\n");
    }

    #[test]
    fn only_kitty_receives_window_control_sequences() {
        assert!(routes_window_commands("xterm-kitty", "", false));
        assert!(routes_window_commands("xterm-256color", "", true));
        for (term, program) in [
            ("xterm-ghostty", ""),
            ("xterm-kitty", "ghostty"),
            ("xterm-256color", "ghostty"),
            ("tmux-256color", "tmux"),
            ("xterm-256color", "crit"),
        ] {
            assert!(!routes_window_commands(term, program, true));
        }
    }

    #[test]
    fn configured_palette_follows_theme_changes_and_local_overrides() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("kitty.conf");
        let theme = directory.path().join("current-theme.conf");
        fs::write(&config, "include current-theme.conf\nforeground #c0caf5\n").unwrap();
        fs::write(
            &theme,
            "include kitty.conf\nforeground #ffffff\nbackground #281e27\n",
        )
        .unwrap();
        let colors = configured_colors(&config).unwrap();
        assert_eq!(colors.background, [40, 30, 39]);
        assert_eq!(colors.foreground, [192, 202, 245]);
        fs::write(&theme, "background #f5f2ef\n").unwrap();
        assert_eq!(
            configured_colors(&config).unwrap().background,
            [245, 242, 239]
        );
    }

    #[test]
    fn config_location_honors_xdg_and_empty_fallback_without_mutating_environment() {
        let home = Some(OsStr::new("/home/tester"));
        assert_eq!(
            config_directory(None, Some(OsStr::new("/tmp/config")), home).unwrap(),
            Path::new("/tmp/config/kitty")
        );
        assert_eq!(
            config_directory(None, Some(OsStr::new("")), home).unwrap(),
            Path::new("/home/tester/.config/kitty")
        );
        assert!(config_directory(None, None, None).is_err());
        assert!(config_directory(None, Some(OsStr::new("relative")), home).is_err());
    }

    #[test]
    fn kitty_config_directory_always_wins_and_is_made_absolute() {
        let temporary = tempfile::tempdir().unwrap();
        let explicit = temporary.path().join("explicit");
        let home = temporary.path().join("home");
        let real = home.join(".config/kitty");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("kitty.conf"), b"font_size 15\n").unwrap();
        assert_eq!(
            config_directory(
                Some(explicit.as_os_str()),
                Some(temporary.path().as_os_str()),
                Some(home.as_os_str()),
            )
            .unwrap(),
            explicit
        );
        assert_eq!(
            config_directory(Some(OsStr::new("relative/kitty")), None, None).unwrap(),
            env::current_dir().unwrap().join("relative/kitty")
        );
        // An empty value counts as unset.
        assert_eq!(
            config_directory(Some(OsStr::new("")), None, Some(home.as_os_str())).unwrap(),
            real
        );
    }

    #[test]
    fn existing_kitty_conf_is_not_shadowed_by_an_unused_xdg_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let xdg = temporary.path().join("xdg");
        let home = temporary.path().join("home");
        let real = home.join(".config/kitty");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("kitty.conf"), b"font_size 15\n").unwrap();
        let (xdg_env, home_env) = (Some(xdg.as_os_str()), Some(home.as_os_str()));
        // Kitty reads the first kitty.conf that exists, which is not in the unused XDG directory.
        assert_eq!(config_directory(None, xdg_env, home_env).unwrap(), real);
        // A relative XDG_CONFIG_HOME is invalid, so it cannot win either.
        assert_eq!(
            config_directory(None, Some(OsStr::new("relative")), home_env).unwrap(),
            real
        );
        // Once XDG holds a kitty.conf it keeps priority.
        let chosen = xdg.join("kitty");
        fs::create_dir_all(&chosen).unwrap();
        fs::write(chosen.join("kitty.conf"), b"").unwrap();
        assert_eq!(config_directory(None, xdg_env, home_env).unwrap(), chosen);
        // With no kitty.conf anywhere, XDG_CONFIG_HOME is still where one is created.
        fs::remove_file(chosen.join("kitty.conf")).unwrap();
        fs::remove_file(real.join("kitty.conf")).unwrap();
        assert_eq!(config_directory(None, xdg_env, home_env).unwrap(), chosen);
    }

    #[test]
    fn install_preserves_existing_bytes_and_is_idempotent() {
        let temporary = tempfile::tempdir().unwrap();
        let config_path = temporary.path().join("kitty.conf");
        let original =
            b"# user's config: \xff\r\nmap ctrl+shift+, launch --location=vsplit --cwd=current";
        fs::write(&config_path, original).unwrap();
        let installed = install_in(temporary.path()).unwrap();
        let mut expected = original.to_vec();
        expected.extend_from_slice(b"\r\ninclude crit.conf\r\n");
        assert_eq!(fs::read(&config_path).unwrap(), expected);
        assert!(fs::read(&installed).unwrap().starts_with(MANAGED_HEADER));
        assert_eq!(install_in(temporary.path()).unwrap(), installed);
        assert_eq!(fs::read(&config_path).unwrap(), expected);
    }

    #[test]
    fn concurrent_installs_append_the_include_once() {
        let directory = tempfile::tempdir().unwrap();
        let ready = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    ready.wait();
                    install_in(directory.path()).unwrap();
                });
            }
        });
        assert_eq!(
            fs::read(directory.path().join("kitty.conf")).unwrap(),
            b"include crit.conf\n"
        );
        assert_eq!(
            fs::read(directory.path().join("crit.conf")).unwrap(),
            INTEGRATION
        );
    }

    #[test]
    fn kitty_config_cannot_include_itself_through_a_symlink() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("crit.conf"), INTEGRATION).unwrap();
        std::os::unix::fs::symlink("crit.conf", directory.path().join("kitty.conf")).unwrap();
        assert!(install_in(directory.path()).is_err());
        assert_eq!(
            fs::read(directory.path().join("crit.conf")).unwrap(),
            INTEGRATION
        );
    }

    #[test]
    fn unmanaged_file_refusal_preserves_both_files() {
        let temporary = tempfile::tempdir().unwrap();
        let managed = temporary.path().join("crit.conf");
        let config = temporary.path().join("kitty.conf");
        fs::write(&managed, b"# user's file\n").unwrap();
        fs::write(&config, b"font_size 13\n").unwrap();
        assert!(install_in(temporary.path()).is_err());
        assert_eq!(fs::read(&managed).unwrap(), b"# user's file\n");
        assert_eq!(fs::read(&config).unwrap(), b"font_size 13\n");
    }

    #[test]
    fn existing_include_recognition_obeys_kitty_comment_and_continuation_rules() {
        assert!(has_include(
            b"# comment\n  include\tcrit.conf \r\nfont_size 12\n"
        ));
        assert!(has_include(b"include ./crit.conf\n"));
        assert!(!has_include(b"# include crit.conf\n"));
        assert!(!has_include(b"include crit.conf.backup\n"));
        assert!(!has_include(
            b"include crit.conf # not an inline comment in Kitty\n"
        ));
        assert!(!has_include(b"include crit.conf\n\\.backup\n"));
        let temporary = tempfile::tempdir().unwrap();
        let config = temporary.path().join("kitty.conf");
        let original = b"font_size 12\n  include\tcrit.conf \n";
        fs::write(&config, original).unwrap();
        install_in(temporary.path()).unwrap();
        assert_eq!(fs::read(&config).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn managed_symlink_is_refused_but_user_config_symlink_is_preserved() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().unwrap();
        let target = temporary.path().join("user.conf");
        fs::write(&target, b"font_size 12\n").unwrap();
        let directory = temporary.path().join("kitty");
        fs::create_dir(&directory).unwrap();
        let managed = directory.join("crit.conf");
        symlink(&target, &managed).unwrap();
        assert!(install_in(&directory).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"font_size 12\n");
        assert!(!directory.join("kitty.conf").exists());
        fs::remove_file(&managed).unwrap();
        let config = directory.join("kitty.conf");
        symlink(&target, &config).unwrap();
        install_in(&directory).unwrap();
        assert!(
            fs::symlink_metadata(&config)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read(&target).unwrap(),
            b"font_size 12\ninclude crit.conf\n"
        );
    }
}
