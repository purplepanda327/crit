//! Select the newest verified release at launch. Every executable has an immutable
//! pathname because a live window uses that same path to start its private helpers.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::{Duration, Instant},
};

const PROJECT: &str = "https://github.com/purplepanda327/crit/releases";
const MANIFEST_LIMIT: u64 = 64 * 1024;
const ASSET_LIMIT: u64 = 128 * 1024 * 1024;
const CHECK_TIMEOUT: Duration = Duration::from_secs(3);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45);
const CHECKED_PID: &str = "CRIT_RELEASE_CHECKED_PID";
const LEASE: &str = "CRIT_RELEASE_LEASE";

fn target() -> Option<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => Some("crit-macos-arm64"),
        ("macos", "x86_64") => Some("crit-macos-x86_64"),
        ("linux", "aarch64") => Some("crit-linux-aarch64"),
        ("linux", "x86_64") => Some("crit-linux-x86_64"),
        _ => None,
    }
}

fn hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Debug, PartialEq, Eq)]
struct Release {
    build: u64,
    commit: String,
}

impl Release {
    fn new(build: u64, commit: &str) -> Option<Self> {
        (build > 0 && hex(commit, 40)).then(|| Self {
            build,
            commit: commit.to_owned(),
        })
    }

    fn dirname(&self) -> String {
        format!("build-{}-{}", self.build, self.commit)
    }

    fn from_dir(name: &OsStr) -> Option<Self> {
        let (build, commit) = name.to_str()?.strip_prefix("build-")?.split_once('-')?;
        let release = Self::new(build.parse().ok()?, commit)?;
        (OsStr::new(&release.dirname()) == name).then_some(release)
    }
}

fn running_release() -> Option<Release> {
    Release::new(
        option_env!("CRIT_RELEASE_BUILD")?.parse().ok()?,
        option_env!("CRIT_RELEASE_COMMIT")?,
    )
}

pub(crate) fn version() -> String {
    let version = env!("CARGO_PKG_VERSION");
    match running_release() {
        Some(release) => format!("{version} (build {}, {})", release.build, release.commit),
        None => version.to_owned(),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Asset {
    size: u64,
    sha256: String,
}

impl Asset {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=ASSET_LIMIT).contains(&self.size) && hex(&self.sha256, 64),
            "invalid release asset"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct Manifest {
    version: u32,
    build: u64,
    commit: String,
    tag: String,
    assets: BTreeMap<String, Asset>,
}

struct Download {
    release: Release,
    asset: Asset,
    url: String,
}

fn json<T: DeserializeOwned>(reader: impl Read) -> Result<T> {
    let mut bytes = Vec::new();
    reader.take(MANIFEST_LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MANIFEST_LIMIT,
        "oversized release metadata"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

fn manifest(body: impl Read, target: &str) -> Result<Download> {
    let mut manifest: Manifest = json(body)?;
    ensure!(manifest.version == 1, "unknown release manifest version");
    let release =
        Release::new(manifest.build, &manifest.commit).context("invalid release identity")?;
    let canonical = format!("build-{}", release.commit);
    ensure!(
        manifest.tag == canonical || manifest.tag == format!("{canonical}-{}", release.build),
        "release tag does not match its commit and build"
    );
    let asset = manifest
        .assets
        .remove(target)
        .context("no release for this platform")?;
    asset.validate()?;
    Ok(Download {
        release,
        asset,
        url: format!("{PROJECT}/download/{}/{target}", manifest.tag),
    })
}

fn get(agent: &ureq::Agent, url: &str, timeout: Duration) -> Result<impl Read + use<>> {
    let response = agent
        .get(url)
        .config()
        .timeout_global(Some(timeout))
        .build()
        .call()?;
    ensure!(response.status() == 200, "incomplete HTTP response");
    Ok(response.into_body().into_reader())
}

fn fetch(cache: &Path, target: &str, running: u64) -> Result<()> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(5)
        .timeout_connect(Some(CHECK_TIMEOUT))
        .user_agent(concat!("crit/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let body = get(
        &agent,
        &format!("{PROJECT}/latest/download/crit-update.json"),
        CHECK_TIMEOUT,
    )?;
    let download = manifest(body, target)?;
    install(cache, running, &download.release, &download.asset, || {
        get(&agent, &download.url, DOWNLOAD_TIMEOUT)
    })
}

fn enabled() -> bool {
    !cfg!(test)
        && env::var_os("CRIT_NO_SELF_UPDATE").as_deref() != Some(OsStr::new("1"))
        && unsafe { libc::getuid() == libc::geteuid() && libc::getgid() == libc::getegid() }
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

// Resolve a user-configured cache base to its actual path. Each ancestor must
// prevent other users from replacing a child we own (including in sticky /tmp).
fn trusted_base(path: &Path, create: bool) -> Result<PathBuf> {
    let canonical = match path.canonicalize() {
        Ok(path) => path,
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
            let parent = trusted_base(path.parent().context("missing cache parent")?, true)?;
            let new = parent.join(path.file_name().context("missing cache name")?);
            owned_directory(&new, true)?;
            return Ok(new);
        }
        Err(error) => return Err(error.into()),
    };
    for ancestor in canonical.ancestors() {
        let meta = fs::symlink_metadata(ancestor)?;
        ensure!(
            meta.is_dir()
                && (meta.uid() == uid() || meta.uid() == 0)
                && (meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0),
            "untrusted cache base"
        );
    }
    Ok(canonical)
}

fn owned_directory(path: &Path, create: bool) -> Result<()> {
    if create {
        match DirBuilder::new().mode(0o700).create(path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            result => result?,
        }
    }
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o022 == 0,
        "untrusted release directory"
    );
    Ok(())
}

fn cache_directory(create: bool) -> Result<PathBuf> {
    let absolute = |key| {
        env::var_os(key)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let base = absolute("XDG_CACHE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".cache")))
        .context("no absolute release cache location")?;
    let mut path = trusted_base(&base, create)?;
    for name in [
        "crit",
        "releases",
        target().context("unsupported platform")?,
    ] {
        path.push(name);
        owned_directory(&path, create)?;
    }
    Ok(path)
}

fn regular(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == uid() && meta.nlink() == 1 && meta.mode() & 0o6022 == 0,
        "untrusted release file"
    );
    Ok(file)
}

fn generations(cache: &Path) -> io::Result<Vec<Release>> {
    let mut builds: Vec<_> = fs::read_dir(cache)?
        .filter_map(|entry| Release::from_dir(&entry.ok()?.file_name()))
        .collect();
    builds.sort_unstable_by_key(|release| std::cmp::Reverse(release.build));
    Ok(builds)
}

fn copy_verified(body: impl Read, mut destination: impl Write, asset: &Asset) -> Result<()> {
    asset.validate()?;
    let mut body = body.take(asset.size + 1);
    let mut buffer = [0; 65536];
    let mut hash = Sha256::new();
    let mut size = 0;
    loop {
        let n = body.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        ensure!(size <= asset.size, "oversized release download");
        hash.update(&buffer[..n]);
        destination.write_all(&buffer[..n])?;
    }
    ensure!(
        size == asset.size && format!("{:x}", hash.finalize()) == asset.sha256,
        "incomplete or damaged release"
    );
    Ok(())
}

#[derive(PartialEq, Serialize, Deserialize)]
struct FileStamp {
    device: u64,
    inode: u64,
    change_seconds: i64,
    change_nanos: i64,
}

impl FileStamp {
    fn of(meta: &fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            change_seconds: meta.ctime(),
            change_nanos: meta.ctime_nsec(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    #[serde(flatten)]
    asset: Asset,
    #[serde(default)]
    verified: Option<FileStamp>,
}

fn verified(dir: &Path) -> Result<File> {
    owned_directory(dir, false)?;
    let receipt: Receipt = json(regular(&dir.join("asset.json"))?)?;
    receipt.asset.validate()?;
    let mut binary = regular(&dir.join("crit"))?;
    binary.try_lock_shared()?;
    let meta = binary.metadata()?;
    ensure!(
        meta.nlink() == 1 && meta.len() == receipt.asset.size && meta.mode() & 0o100 != 0,
        "invalid cached executable"
    );
    // Only our private receipt can vouch for the exact inode we verified. A
    // replacement, content/permission change, or coarse timestamp requires a hash.
    let stamp = FileStamp::of(&meta);
    if stamp.change_nanos == 0 || receipt.verified.as_ref() != Some(&stamp) {
        copy_verified(&mut binary, io::sink(), &receipt.asset)?;
    }
    Ok(binary)
}

// A private staging directory contains only these files. Leave unrelated entries alone.
fn remove_generation(dir: &Path) -> Result<()> {
    owned_directory(dir, false)?;
    // Serialize removal against dispatch and any window still using this path.
    let binary = dir.join("crit");
    let _guard = match fs::symlink_metadata(&binary) {
        Ok(_) => {
            let file = regular(&binary)?;
            file.try_lock()?;
            fs::remove_file(&binary)?;
            Some(file)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    match fs::remove_file(dir.join("asset.json")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        result => result?,
    }
    Ok(fs::remove_dir(dir)?)
}

fn prune(cache: &Path) -> Result<()> {
    let builds = generations(cache)?;
    let frontend = frontend_directory(cache, &builds);
    let mut kept = 0;
    for release in builds {
        let dir = cache.join(release.dirname());
        if kept < 2 && verified(&dir).is_ok() {
            kept += 1;
        } else if frontend.as_ref() != Some(&dir) {
            let _ = remove_generation(&dir);
        }
    }
    Ok(())
}

fn install<R: Read>(
    cache: &Path,
    running: u64,
    release: &Release,
    asset: &Asset,
    download: impl FnOnce() -> Result<R>,
) -> Result<()> {
    if release.build <= running {
        return Ok(());
    }
    asset.validate()?;
    let directory = File::open(cache)?;
    let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
    loop {
        match directory.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(err) => return Err(err.into()),
        }
    }
    // Other launches may have completed this or a later build while we checked.
    if generations(cache)?
        .into_iter()
        .take_while(|r| r.build >= release.build)
        .any(|r| verified(&cache.join(r.dirname())).is_ok())
    {
        return Ok(());
    }
    // Holding the only writer lease means any existing stage was interrupted.
    for entry in fs::read_dir(cache)?.flatten() {
        if entry.file_name().as_bytes().starts_with(b".download-") {
            let _ = remove_generation(&entry.path());
        }
    }
    let stage = tempfile::Builder::new()
        .prefix(".download-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(cache)?;
    let mut binary = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(stage.path().join("crit"))?;
    copy_verified(download()?, &mut binary, asset)?;
    binary.set_permissions(Permissions::from_mode(0o500))?;
    binary.sync_all()?;
    let receipt = Receipt {
        asset: asset.clone(),
        verified: Some(FileStamp::of(&binary.metadata()?)),
    };
    drop(binary);
    let mut info = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(stage.path().join("asset.json"))?;
    serde_json::to_writer(&mut info, &receipt)?;
    info.sync_all()?;
    File::open(stage.path())?.sync_all()?;
    let dest = cache.join(release.dirname());
    if fs::symlink_metadata(&dest).is_ok() {
        remove_generation(&dest)?;
    }
    fs::rename(stage.path(), &dest)?;
    directory.sync_all()?;
    let _ = prune(cache);
    Ok(())
}

fn cached_layout(executable: &Path) -> bool {
    let Some(dir) = executable.parent() else {
        return false;
    };
    executable.file_name() == Some(OsStr::new("crit"))
        && dir.file_name().and_then(Release::from_dir).is_some()
        && dir.parent().is_some_and(|p| {
            target().is_some_and(|asset| p.ends_with(Path::new("crit/releases").join(asset)))
        })
}

fn cache_of(executable: &Path) -> Option<PathBuf> {
    if !cached_layout(executable) {
        return None;
    }
    let cache = trusted_base(executable.parent()?.parent()?, false).ok()?;
    owned_directory(&cache, false).ok()?;
    Some(cache)
}

// A tmux server can close all inherited descriptors and start the child later
// from its own environment. Keep the first valid generation as its launcher.
fn frontend_directory(cache: &Path, newest_first: &[Release]) -> Option<PathBuf> {
    newest_first
        .iter()
        .rev()
        .map(|build| cache.join(build.dirname()))
        .find(|dir| verified(dir).is_ok())
}

pub(crate) fn frontend_executable() -> Result<PathBuf> {
    let executable = env::current_exe()?;
    if enabled()
        && let Some(cache) = cache_of(&executable)
        && let Ok(builds) = generations(&cache)
        && let Some(dir) = frontend_directory(&cache, &builds)
    {
        return Ok(dir.join("crit"));
    }
    Ok(executable)
}

pub(crate) fn use_frontend_cache() {
    if !enabled() {
        return;
    }
    let cache = env::current_exe()
        .ok()
        .and_then(|exe| cache_of(&exe))
        .or_else(|| cache_directory(false).ok());
    if let Some(cache) = cache {
        let _ = dispatch(&cache, running_release().map_or(0, |r| r.build), false);
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn desktop_lease() -> Result<File> {
    // GTK embeds this build's private UI protocol. Keep its exact executable
    // alive across exec into Python until VTE has started the matching child.
    let file = File::open("/proc/self/exe")?;
    if cached_layout(&env::current_exe()?) {
        file.try_lock_shared()?;
    }
    cloexec(file.as_raw_fd(), false)?;
    Ok(file)
}

fn cloexec(fd: i32, enabled: bool) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = if enabled {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn inherited_lease(file: &File) -> Option<i32> {
    let value = env::var(LEASE).ok()?;
    let (pid, descriptor) = value.split_once('-')?;
    let fd = descriptor.parse().ok()?;
    if pid.parse().ok() != Some(std::process::id()) || fd < 3 || fd == file.as_raw_fd() {
        return None;
    }
    let mut stat = std::mem::MaybeUninit::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    let meta = file.metadata().ok()?;
    // st_dev and st_ino have different types on Linux and Darwin.
    #[allow(clippy::unnecessary_cast)]
    (stat.st_dev as u64 == meta.dev() && stat.st_ino as u64 == meta.ino()).then_some(fd)
}

pub(crate) fn pin_running() {
    static PIN: OnceLock<Option<File>> = OnceLock::new();
    PIN.get_or_init(|| {
        let executable = env::current_exe().ok()?;
        if !cached_layout(&executable) {
            return None;
        }
        let file = regular(&executable).ok()?;
        if let Some(fd) = inherited_lease(&file)
            && cloexec(fd, true).is_ok()
            && unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) } == 0
        {
            // Keep the selecting image's lease as the sole process pin until exit
            // or its next exec. The extra File used to check its identity drops here.
            return None;
        }
        file.try_lock_shared().ok()?;
        Some(file)
    });
}

fn command(binary: &Path, mut args: impl Iterator<Item = OsString>) -> Command {
    let mut command = Command::new(binary);
    if let Some(name) = args.next() {
        command.arg0(name);
    }
    command.args(args);
    command
}

fn dispatch(cache: &Path, running: u64, checked: bool) -> Result<()> {
    for release in generations(cache)?
        .into_iter()
        .take_while(|r| r.build > running)
    {
        let dir = cache.join(release.dirname());
        let Ok(file) = verified(&dir) else { continue };
        let binary = dir.join("crit");
        if env::current_exe().ok().as_ref() == Some(&binary) {
            return Ok(());
        }
        let pid = std::process::id();
        let mut command = command(&binary, env::args_os());
        if checked {
            command.env(CHECKED_PID, pid.to_string());
        }
        let fd = file.as_raw_fd();
        command.env(LEASE, format!("{pid}-{fd}"));
        cloexec(fd, false)?;
        let _ = command.exec();
        // The OS declined to start this release. Try the previous usable one.
        let _ = cloexec(fd, true);
    }
    Ok(())
}

pub(crate) fn use_cached() {
    if enabled()
        && let Ok(cache) = cache_directory(false)
    {
        let _ = dispatch(&cache, running_release().map_or(0, |r| r.build), false);
    }
}

fn should_check() -> bool {
    enabled() && env::var(CHECKED_PID).ok().and_then(|s| s.parse().ok()) != Some(std::process::id())
}

/// A source installation with no verified release yet can still acquire
/// its first published build and dispatch to it on the same launch.
pub(crate) fn bootstrap() {
    if running_release().is_none() {
        on_open();
    }
}

/// The launcher already selected the newest verified executable. Refresh
/// the cache for the next window without replacing a live UI or its helpers.
pub(crate) fn refresh() -> Option<std::thread::JoinHandle<()>> {
    if !should_check() {
        return None;
    }
    let target = target()?;
    let running = running_release()?.build;
    std::thread::Builder::new()
        .name("crit-release".into())
        .spawn(move || {
            if let Ok(cache) = cache_directory(true) {
                let _ = fetch(&cache, target, running);
            }
        })
        .ok()
}

pub(crate) fn on_open() {
    if !should_check() {
        return;
    }
    if let Some(target) = target()
        && let Ok(cache) = cache_directory(true)
    {
        let running = running_release().map_or(0, |r| r.build);
        let _ = fetch(&cache, target, running);
        let _ = dispatch(&cache, running, true);
    }
}

#[cfg(test)]
mod tests;
