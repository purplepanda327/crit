mod codex;
mod installer;
mod policy;
mod watchdog;
pub(crate) use watchdog::run as watchdog;

use crate::{intent::Agent, restore};
use anyhow::{Context, Result};
use semver::Version;
use std::{
    env,
    ffi::{CString, OsStr},
    fs::{self, File, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, ExitStatus, Stdio},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

/// How long an updater may run, even after Crit has quit. One still running by then has hung, as
/// `opencode upgrade` has: left waiting in epoll for hours, holding its runtime's memory and waking
/// the CPU, until killed by hand.
const UPDATE_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// How long an updater stopped at its deadline gets to clean up before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(30);
const DIAGNOSTIC_BYTES: u64 = 4096;
/// A version lookup must not leave a runtime or network request hanging.
const CHECK_DEADLINE: Duration = Duration::from_secs(15);

const OPENCODE_PACKAGE: &str = "@opencode/cli";

/// Each worker owns a reference while it can still start an installer, even if
/// the window drops its checks during a probe.
#[derive(Clone)]
struct UpdateLease {
    file: Arc<File>,
    // Left behind only if this window dies before completing the probe.
    probe: Option<PathBuf>,
}

impl UpdateLease {
    fn install(&self, path: &Path, arguments: &[impl AsRef<OsStr>]) -> Result<UpdateProcess> {
        // The detached watchdog has no input. Pass the locked file description
        // as its stdin so the lock survives Crit exiting, without making any
        // descriptor inheritable by concurrent launches. It gives the installer
        // /dev/null and drops the lock on exit, including at the deadline.
        let installer = UpdateProcess::supervised(
            path,
            arguments,
            UPDATE_DEADLINE,
            STOP_GRACE,
            self.file.try_clone()?.into(),
            None,
        )?;
        // The detached watchdog now owns this install, even if Crit quits.
        self.probe_finished();
        Ok(installer)
    }

    fn probe_finished(&self) {
        if let Some(path) = &self.probe {
            let _ = fs::remove_file(path);
        }
    }

    fn native(&self, path: &Path, arguments: &[&str]) -> Result<Check> {
        let _writer = installer::writer(path);
        // A brief DNS failure during the initial lookup is safe to retry.
        // Never replay a partial installation or double a long network wait.
        let mut process = self.install(path, arguments)?;
        if let Err(error) = process.wait() {
            if matches!(&error, Failure::Error(detail)
                if detail.contains("Failed to check for updates:") && dns_failure(detail))
                && process.started.elapsed() < Duration::from_secs(1)
            {
                std::thread::sleep(Duration::from_millis(120));
                self.install(path, arguments)?.wait()?;
            } else {
                return Err(error.into());
            }
        }
        Ok(Check::Ready)
    }

    #[cfg(test)]
    fn test() -> Self {
        Self {
            file: Arc::new(tempfile::tempfile().unwrap()),
            probe: None,
        }
    }
}

// A private, automatically removed file captures both streams without pipe
// backpressure, updater banners, or unbounded in-memory output buffers.
struct UpdateProcess {
    child: Child,
    output: File,
    started: Instant,
    deadline: Duration,
}

/// Why an updater did not succeed.
#[derive(Debug)]
enum Failure {
    /// It was still running at its deadline, and was stopped.
    TimedOut(Duration),
    /// It could not start or be waited for, or it exited unsuccessfully: how, and the end of
    /// what it printed.
    Error(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut(deadline) => write!(f, "timed out after {}", in_words(*deadline)),
            Self::Error(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for Failure {}

fn dns_failure(detail: &str) -> bool {
    detail
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|code| code == "EAI_AGAIN")
        || detail
            .to_ascii_lowercase()
            .contains("temporary failure in name resolution")
}

impl UpdateProcess {
    /// Installers get their own watchdog, which outlives the Crit window.
    #[cfg(test)]
    fn spawn(program: &str, argument: &str, deadline: Duration) -> Result<Option<Self>> {
        let Some(path) = locate(program).with_context(|| format!("find {program}"))? else {
            return Ok(None);
        };
        Self::supervised(
            &path,
            &[argument],
            deadline,
            STOP_GRACE,
            Stdio::null(),
            None,
        )
        .map(Some)
    }

    fn probe(path: &Path, arguments: &[impl AsRef<OsStr>]) -> Result<Self> {
        Self::supervised(
            path,
            arguments,
            CHECK_DEADLINE,
            Duration::ZERO,
            Stdio::null(),
            None,
        )
    }

    /// A package manager can emit warnings on stderr alongside valid JSON on stdout.
    fn probe_json(path: &Path, arguments: &[&str]) -> Result<serde_json::Value> {
        let stdout = Self::probe_output(path, arguments)?;
        serde_json::from_reader(stdout).context("read package metadata")
    }

    fn probe_output(path: &Path, arguments: &[&str]) -> Result<File> {
        Self::probe_output_allowing(path, arguments, |_, _| false)
    }

    fn probe_output_allowing(
        path: &Path,
        arguments: &[&str],
        accept: impl FnOnce(ExitStatus, &File) -> bool,
    ) -> Result<File> {
        let mut stdout = tempfile::tempfile()?;
        let mut process = Self::supervised(
            path,
            arguments,
            CHECK_DEADLINE,
            Duration::ZERO,
            Stdio::null(),
            Some(stdout.try_clone()?),
        )?;
        let status = process.child.wait()?;
        anyhow::ensure!(
            stdout.metadata()?.len() <= 1024 * 1024,
            "update probe output too large"
        );
        stdout.rewind()?;
        if !status.success() {
            if !accept(status, &stdout) {
                process.outcome(status)?;
            }
            stdout.rewind()?;
        }
        Ok(stdout)
    }

    fn supervised(
        path: &Path,
        arguments: &[impl AsRef<OsStr>],
        deadline: Duration,
        grace: Duration,
        stdin: Stdio,
        stdout: Option<File>,
    ) -> Result<Self> {
        let context = || {
            format!(
                "start {} {}",
                path.display(),
                arguments
                    .iter()
                    .map(|arg| arg.as_ref().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        let mut command = watchdog::command(deadline, grace, path, arguments)?;
        let output = tempfile::tempfile().context("capture updater output")?;
        let started = Instant::now();
        let child = command
            .stdin(stdin)
            .stdout(match stdout {
                Some(file) => file,
                None => output.try_clone()?,
            })
            .stderr(output.try_clone()?)
            .env("NO_COLOR", "1")
            .process_group(0)
            .spawn()
            .with_context(context)?;
        Ok(Self {
            child,
            output,
            started,
            deadline,
        })
    }

    fn diagnostic(&mut self) -> Result<String> {
        let length = self.output.metadata()?.len();
        self.output
            .seek(SeekFrom::Start(length.saturating_sub(DIAGNOSTIC_BYTES)))?;
        let mut bytes = Vec::with_capacity(length.min(DIAGNOSTIC_BYTES) as usize);
        (&mut self.output)
            .take(DIAGNOSTIC_BYTES)
            .read_to_end(&mut bytes)?;
        // Keep terminal control bytes out of the UI. The child receives NO_COLOR;
        // preserving the end of its output keeps the actual error, not its logo.
        let message: String = String::from_utf8_lossy(&bytes)
            .trim()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        Ok(message)
    }

    fn wait(&mut self) -> Result<(), Failure> {
        let status = self
            .child
            .wait()
            .map_err(|error| Failure::Error(error.to_string()))?;
        self.outcome(status)
    }

    fn outcome(&mut self, status: ExitStatus) -> Result<(), Failure> {
        if status.success() {
            return Ok(());
        }
        // Before the deadline, status 124 is the updater's own.
        if self.started.elapsed() >= self.deadline && status.code() == Some(124) {
            return Err(Failure::TimedOut(self.deadline));
        }
        let detail = self
            .diagnostic()
            .unwrap_or_else(|error| format!("could not read updater output: {error}"));
        Err(Failure::Error(if detail.is_empty() {
            status.to_string()
        } else {
            format!("{status}: {detail}")
        }))
    }
}

enum Check {
    Ready,
    Available(String),
}

/// Background release checks and the installers they start. Dropping this never interrupts an
/// installer; its separate watchdog still holds it to the deadline.
#[derive(Default)]
pub struct Checks {
    pending: Option<mpsc::Receiver<UpdateResult>>,
    active: Vec<&'static str>,
    // Independent of workspace ownership. Two simultaneous launches share one pass.
    lease: Option<Arc<File>>,
}

type UpdateResult = (&'static str, Result<Check, Failure>);
type UpdateSender = mpsc::Sender<UpdateResult>;

/// A pane opened while the rest of the launch checks run can wait for its
/// own executable in the pane process, without blocking keyboard input.
pub(crate) fn wait_for_agent(agent: Agent) -> Result<()> {
    let Ok(state) = restore::state_directory() else {
        return Ok(());
    };
    let path = state.join("agent-updates").join(agent.as_str());
    if let Ok(file) = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
    {
        file.lock_shared()?;
    }
    Ok(())
}

/// Launcher preferences govern starting chats, not maintaining installed programs.
pub fn start(project: Option<&Path>) -> Checks {
    let (tx, rx) = mpsc::channel();
    let mut checks = Checks {
        pending: Some(rx),
        ..Checks::default()
    };
    // A concurrent installer may temporarily remove the executable it is replacing.
    let mut begin = || -> Result<()> {
        let directory = restore::state_directory()?.join("agent-updates");
        let file = Arc::new(restore::private_directory(&directory)?);
        match file.try_lock() {
            Ok(()) => {
                checks.active = dispatch(&directory, &file, &tx, project, false);
                if !checks.active.is_empty() {
                    checks.lease = Some(file);
                } else {
                    checks.pending = None;
                }
            }
            Err(TryLockError::WouldBlock) => {
                let tx = tx.clone();
                let project = project.map(Path::to_owned);
                std::thread::Builder::new()
                    .name("wait-for-agent-updates".into())
                    .spawn(move || {
                        // Serialize survivors too. Only the first retries probes
                        // interrupted by a window closing before installer startup.
                        if let Err(error) = file.lock() {
                            let _ = tx.send(("Agent", Err(Failure::Error(error.to_string()))));
                        } else {
                            dispatch(&directory, &file, &tx, project.as_deref(), true);
                        }
                    })?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    };
    if let Err(error) = begin() {
        let _ = tx.send((
            "Agent",
            Err(Failure::Error(format!("lock updates: {error:#}"))),
        ));
    }
    checks
}

fn dispatch(
    directory: &Path,
    file: &Arc<File>,
    tx: &UpdateSender,
    project: Option<&Path>,
    interrupted_only: bool,
) -> Vec<&'static str> {
    let mut started = Vec::new();
    // Keep the latest diagnostics private. Workers can finish after the
    // launch screen is gone, so logging cannot depend on the UI polling.
    let log = if interrupted_only {
        None
    } else {
        tempfile::NamedTempFile::new_in(directory)
            .ok()
            .and_then(|temp| temp.persist(directory.join("last.log")).ok())
            .map(Arc::new)
    };
    let tx = tx.clone();
    let report = move |name, result: Result<Check, Failure>| {
        if let Some(file) = &log
            && let Some(message) = Checks::message(name, &result)
        {
            let _ = (&**file).write_all(format!("{message}\n").as_bytes());
        }
        let _ = tx.send((name, result));
    };
    for agent in Agent::ALL_AGENTS {
        let (name, program) = (agent.label(), agent.as_str());
        let probe = directory.join(format!("{program}.pending"));
        if interrupted_only && !probe.is_file() {
            continue;
        }
        let path = match locate(program) {
            Ok(Some(path))
                if !path
                    .parent()
                    .is_some_and(|dir| dir.ends_with("node_modules/.bin")) =>
            {
                path
            }
            Ok(_) => {
                if interrupted_only {
                    let _ = fs::remove_file(probe);
                }
                continue;
            }
            Err(error) => {
                started.push(name);
                report(
                    name,
                    Err(Failure::Error(format!("find {program}: {error}"))),
                );
                continue;
            }
        };
        started.push(name);
        // The marker contains no user data. Only a probe interrupted by process
        // exit should survive the lease, never a failed or running installer.
        if let Err(error) = File::create_new(&probe)
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            report(name, Err(Failure::Error(format!("track update: {error}"))));
            continue;
        }
        // Take the lock before returning from dispatch. A user can start this
        // program from a shell as soon as we hand back the terminal.
        let guard = match restore::private_directory(&directory.join(program)).and_then(|file| {
            file.try_lock()?;
            Ok(file)
        }) {
            Ok(file) => file,
            Err(error) => {
                let _ = fs::remove_file(&probe);
                report(name, Err(Failure::Error(error.to_string())));
                continue;
            }
        };
        let worker = UpdateLease {
            file: file.clone(),
            probe: Some(probe.clone()),
        };
        let project = project.map(Path::to_owned);
        let results = report.clone();
        if let Err(error) = std::thread::Builder::new()
            .name(format!("{program}-update"))
            .spawn(move || {
                let outcome =
                    check_and_update(&worker, agent, &path, project.as_deref()).map_err(|error| {
                        error
                            .downcast::<Failure>()
                            .unwrap_or_else(|error| Failure::Error(format!("{error:#}")))
                    });
                worker.probe_finished();
                drop(guard);
                results(name, outcome);
            })
        {
            let _ = fs::remove_file(&probe);
            report(name, Err(Failure::Error(error.to_string())));
        }
    }
    started
}

impl Checks {
    pub fn is_running(&self) -> bool {
        self.pending.is_some()
    }

    /// Another window may have temporarily removed the executable being
    /// installed. In that case we do not know which checks are outstanding.
    pub fn needs(&self, agent: Agent) -> bool {
        agent != Agent::Shell
            && self.is_running()
            && (self.lease.is_none() || self.active.contains(&agent.label()))
    }

    #[cfg(test)]
    fn spawn(tools: &[(&'static str, &str, &str)], deadline: Duration) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut active = Vec::new();
        for &(name, program, argument) in tools {
            let mut process = match UpdateProcess::spawn(program, argument, deadline) {
                Ok(Some(process)) => process,
                Ok(None) => continue,
                Err(error) => {
                    active.push(name);
                    tx.send((name, Err(Failure::Error(format!("{error:#}")))))
                        .unwrap();
                    continue;
                }
            };
            active.push(name);
            let tx = tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send((name, process.wait().map(|()| Check::Ready)));
            });
        }
        Self {
            pending: Some(rx),
            active,
            lease: None,
        }
    }

    /// New update notices and failures. Successful installs are silent.
    pub fn poll(&mut self) -> Vec<String> {
        let mut messages = Vec::new();
        while let Some(pending) = &self.pending {
            let (name, result) = match pending.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.lease = None;
                    break;
                }
            };
            self.active.retain(|&tool| tool != name);
            if let Some(message) = Self::message(name, &result) {
                messages.push(message);
            }
        }
        messages
    }

    fn message(name: &str, result: &Result<Check, Failure>) -> Option<String> {
        let failure = match result {
            Ok(Check::Ready) => return None,
            Ok(Check::Available(message)) => return Some(message.clone()),
            Err(Failure::TimedOut(deadline)) => format!("timed out after {}", in_words(*deadline)),
            Err(Failure::Error(detail)) => format!("failed: {detail}"),
        };
        Some(format!(
            "{name} update {failure}. Continuing with the installed version."
        ))
    }
}

fn check_and_update(
    lease: &UpdateLease,
    agent: Agent,
    path: &Path,
    project: Option<&Path>,
) -> Result<Check> {
    match agent {
        Agent::Omp => {
            // A Homebrew keg belongs to brew even when OMP has its own
            // background installer. Never run two installers on the same CLI.
            if let Some(check) = installer::brew(lease, path, &["omp"], true)? {
                return Ok(check);
            }
            // Ask OMP for the effective setting, including profiles and overlays.
            // Its background installer owns the channel when enabled.
            let config =
                UpdateProcess::probe_json(path, &["config", "get", "update.auto", "--json"])?;
            match config["value"]
                .as_bool()
                .context("missing OMP update.auto setting")?
            {
                true => Ok(Check::Ready),
                false => lease.native(path, &["update"]),
            }
        }
        Agent::Codex => codex::check(lease, path),
        Agent::Claude | Agent::Gemini => policy::check_managed(lease, agent, path, project),
        Agent::OpenCode => check_opencode(lease, path, policy::opencode()?, release_json),
        Agent::Shell => Ok(Check::Ready),
    }
}

fn check_opencode(
    lease: &UpdateLease,
    path: &Path,
    policy: Option<policy::OpenCode>,
    release: impl Fn(&str) -> Result<serde_json::Value>,
) -> Result<Check> {
    if policy == Some(policy::OpenCode::NoNetwork) {
        return Ok(Check::Ready);
    }
    let install = !matches!(
        policy,
        Some(policy::OpenCode::Notify | policy::OpenCode::Disable)
    );
    if let Some(check) = installer::brew(lease, path, &["opencode", "opencode-v2"], install)? {
        return Ok(check);
    }
    let installed = installed_version(path)?;
    if installed.major != 2 || !installed.pre.is_empty() {
        if !install {
            return Ok(Check::Ready);
        }
        // Custom builds and preview versions do not identify an npm dist-tag. Let the native
        // updater resolve their channel rather than guessing or moving them to stable.
        return lease.native(path, &["upgrade"]);
    }
    let metadata = release("https://registry.npmjs.org/@opencode%2Fcli/latest")?;
    let published = release_version(&metadata, OPENCODE_PACKAGE)?;
    if !published.pre.is_empty()
        || published.major != installed.major
        || !published.cmp_precedence(&installed).is_gt()
    {
        return Ok(Check::Ready);
    }
    // The launcher can be published before its native binary. Do not start an installer
    // until the exact dependency for this machine is available.
    let platform_package = platform_package(env::consts::OS, env::consts::ARCH);
    check_platform_dependency(&metadata, &platform_package)?;
    let platform = release(&format!(
        "https://registry.npmjs.org/{}/{published}",
        platform_package.replace('/', "%2F")
    ))?;
    anyhow::ensure!(
        release_version(&platform, &platform_package)? == published,
        "OpenCode platform release does not match launcher version {published}"
    );
    if !install {
        return Ok(Check::Available(format!(
            "OpenCode {published} is available (installed {installed}). Run `opencode upgrade {published}` to install it."
        )));
    }
    let _writer = installer::writer(path);
    // Pin the exact release we compared in case the feed changes during installation.
    lease
        .install(path, &["upgrade", &published.to_string()])?
        .wait()?;
    installer::verify_update(path, &published)?;
    Ok(Check::Ready)
}

fn release_version(metadata: &serde_json::Value, package: &str) -> Result<Version> {
    anyhow::ensure!(
        metadata["name"] == package,
        "release metadata is not {package}"
    );
    parse_version(
        metadata["version"]
            .as_str()
            .context("release metadata has no version")?,
    )
}

fn platform_package(os: &str, arch: &str) -> String {
    let arch = match arch {
        "x86_64" => "x64",
        "x86" => "ia32",
        "aarch64" => "arm64",
        arch => arch,
    };
    let os = if os == "macos" { "darwin" } else { os };
    format!("@opencode/cli-{os}-{arch}")
}

fn check_platform_dependency(metadata: &serde_json::Value, package: &str) -> Result<()> {
    anyhow::ensure!(
        metadata["optionalDependencies"][package].as_str() == metadata["version"].as_str(),
        "OpenCode release has no matching {package} dependency"
    );
    Ok(())
}

fn parse_version(text: &str) -> Result<Version> {
    let text = text.trim();
    let text = text.strip_prefix("opencode ").unwrap_or(text);
    Version::parse(text.strip_prefix('v').unwrap_or(text))
        .with_context(|| format!("invalid tool version {text:?}"))
}

/// npm's manifest describes this exact executable. Reading it avoids booting OpenCode's runtime
/// just to ask its version; standalone binaries and other installation layouts use `--version`.
fn package_version(path: &Path, name: &str, command: &str) -> Option<Version> {
    let binary = path.canonicalize().ok()?;
    let root = binary.parent()?.parent()?;
    let package: serde_json::Value =
        serde_json::from_reader(File::open(root.join("package.json")).ok()?).ok()?;
    if package["name"] != name {
        return None;
    }
    let entry = package["bin"][command].as_str()?;
    if root.join(entry).canonicalize().ok()? != binary {
        return None;
    }
    parse_version(package["version"].as_str()?).ok()
}

fn installed_version(path: &Path) -> Result<Version> {
    if let Some(version) = package_version(path, OPENCODE_PACKAGE, "opencode") {
        return Ok(version);
    }
    command_version(path)
}

fn command_version(path: &Path) -> Result<Version> {
    let mut output = String::new();
    UpdateProcess::probe_output(path, &["--version"])?.read_to_string(&mut output)?;
    let text = output.trim();
    let text = text.strip_prefix("codex-cli ").unwrap_or(text);
    let text = text.strip_prefix("omp/").unwrap_or(text);
    parse_version(text.strip_suffix(" (Claude Code)").unwrap_or(text))
}

fn release_json(url: &str) -> Result<serde_json::Value> {
    // Keep ureq's environment proxy and NO_PROXY handling. Workbox sets ALL_PROXY to
    // socks5h, which ureq selects before HTTPS_PROXY/HTTP_PROXY: socks-proxy must stay
    // enabled so this path performs the SOCKS handshake and leaves DNS to the proxy.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(CHECK_DEADLINE))
        .user_agent(concat!("crit/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let body = agent
        .get(url)
        .header("Accept", "application/json")
        .call()
        .with_context(|| format!("check release at {url}"))?
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()?;
    serde_json::from_str(&body).context("read release metadata")
}

/// Where `program` is, found the way spawning it finds it: a path with a slash as it is, a name in
/// the first `PATH` folder with an executable file by that name. `None` when there is no file by
/// that name. One that is there but cannot be run, with no other to run instead, is a permission
/// error, as it is to spawn: a failure to start, not a tool that is not installed.
pub(crate) fn locate(program: &str) -> io::Result<Option<PathBuf>> {
    let mut denied = false;
    let mut runnable = |candidate: PathBuf| match fs::metadata(&candidate) {
        Ok(metadata) if metadata.is_file() && executable(&candidate) => Some(candidate),
        Ok(_) => {
            denied = true;
            None
        }
        Err(error) => {
            denied |= error.kind() == io::ErrorKind::PermissionDenied;
            None
        }
    };
    let found = if program.contains('/') {
        runnable(program.into())
    } else {
        env::var_os("PATH").and_then(|path| {
            env::split_paths(&path).find_map(|folder| runnable(folder.join(program)))
        })
    };
    match found {
        None if denied => Err(io::Error::from_raw_os_error(libc::EACCES)),
        found => Ok(found),
    }
}

/// Whether this process may execute `path`.
pub(crate) fn executable(path: &Path) -> bool {
    CString::new(path.as_os_str().as_bytes())
        .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
}

/// `duration` as a report words it: in whole minutes when it is some, otherwise in seconds.
fn in_words(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let (count, unit) = if seconds >= 60 && seconds.is_multiple_of(60) {
        (seconds / 60, "minute")
    } else {
        (seconds, "second")
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Polls until every updater has finished; the errors, in the order they came.
    fn finish(checks: &mut Checks) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut errors = Vec::new();
        while checks.is_running() {
            assert!(Instant::now() < deadline, "an updater never finished");
            errors.extend(checks.poll());
            std::thread::sleep(Duration::from_millis(5));
        }
        errors
    }

    fn wait_for(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "{} never appeared",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn startup_updates_all_installed_agents_once_across_overlapping_launches() {
        // Run with a private PATH in a child. Never launch an actual installed updater.
        if let Some(home) = env::var_os("CRIT_TEST_UPDATE_HOME") {
            assert_eq!(env::var_os("PATH").unwrap(), Path::new(&home).join("bin"));
            let project = env::var_os("CRIT_TEST_PROJECT").map(PathBuf::from);
            let mut primary = start(project.as_deref());
            let mut secondary = start(project.as_deref());
            assert!(primary.lease.is_some() && secondary.lease.is_none());
            assert!(secondary.poll().is_empty() && secondary.is_running());
            assert_eq!(finish(&mut primary), Vec::<String>::new());
            assert_eq!(finish(&mut secondary), Vec::<String>::new());
            return;
        }
        for entry in ["dist/index.js", "bundle/gemini.js"] {
            check_installed_agents(entry);
        }
    }

    fn check_installed_agents(entry: &str) {
        let dir = tempfile::tempdir().unwrap();
        // A package's owning prefix is resolved through symlinks, including TMPDIR.
        let home = &dir.path().canonicalize().unwrap();
        let bin = home.join("bin");
        fs::create_dir(&bin).unwrap();
        let script = |path: PathBuf, content: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("#!/bin/sh\nset -eu\n{content}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        };
        for name in ["omp", "claude"] {
            if name == "claude" && entry == "bundle/gemini.js" {
                // This legacy Claude launcher and Gemini share a global npm prefix.
                let cli = home.join("lib/node_modules/@anthropic-ai/claude-code/cli.js");
                script(
                    cli.clone(),
                    r#"[ "$*" = update ]
/bin/mkdir "$HOME/npm-writer"
/bin/sleep 0.1
echo claude >> "$HOME/calls"
/bin/rmdir "$HOME/npm-writer""#,
                );
                std::os::unix::fs::symlink(cli, bin.join(name)).unwrap();
                continue;
            }
            script(
                bin.join(name),
                &format!(
                    r#"if [ "$*" = 'config get update.auto --json' ]; then echo '{{"value":false}}'; exit 0; fi
[ "$*" = update ]
echo {name} >> "$HOME/calls""#
                ),
            );
        }
        script(
            bin.join("opencode"),
            r#"case "$*" in
  --version) echo 2.0.0-test ;;
  upgrade) echo opencode >> "$HOME/calls" ;;
  *) exit 1 ;;
esac"#,
        );
        let codex = home.join("Caskroom/codex/0.1.0/bin/codex");
        let gemini = home.join("lib/node_modules/@google/gemini-cli");
        for (name, target) in [("codex", codex), ("gemini", gemini.join(entry))] {
            script(
                target.clone(),
                r#"[ "$*" = --version ]
echo "startup warning" >&2
if [ -f "$0.updated" ]; then echo 0.2.0; else echo 0.1.0; fi"#,
            );
            std::os::unix::fs::symlink(target, bin.join(name)).unwrap();
        }
        fs::write(
            gemini.join("package.json"),
            serde_json::json!({"name":"@google/gemini-cli","version":"0.1.0","bin":{"gemini":entry}}).to_string(),
        )
        .unwrap();
        script(
            bin.join("brew"),
            r#"case "$*" in
  'info --json=v2 --cask codex') echo '{"casks":[{"token":"codex","outdated":false,"version":"0.1.0"}]}' ;;
  'outdated --json=v2 --cask codex') echo '{"casks":[{"name":"codex","current_version":"0.2.0","pinned":false}]}'; exit 1 ;;
  'upgrade --cask codex') echo codex >> "$HOME/calls"; : > "$HOME/bin/codex.updated" ;;
  *) exit 1 ;;
esac"#,
        );
        script(
            bin.join("npm"),
            r#"case "$*" in
  'view @google/gemini-cli@latest version --json') echo '"0.2.0"' ;;
  "install --global --include=optional --prefix $HOME @google/gemini-cli@0.2.0")
    /bin/mkdir "$HOME/npm-writer"
    /bin/sleep 0.1
    echo gemini >> "$HOME/calls"; : > "$HOME/bin/gemini.updated"
    /bin/rmdir "$HOME/npm-writer" ;;
  *) exit 1 ;;
esac"#,
        );
        let mut launch = std::process::Command::new(env::current_exe().unwrap());
        launch
            .args([
                "--exact",
                "updates::tests::startup_updates_all_installed_agents_once_across_overlapping_launches",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", home)
            .env("PATH", &bin)
            .env("CRIT_TEST_UPDATE_HOME", home)
            .current_dir(home);
        let result = launch.output().unwrap();
        assert!(result.status.success(), "{result:?}");
        let calls = fs::read_to_string(home.join("calls")).unwrap();
        let mut agents: Vec<_> = calls.lines().collect();
        agents.sort_unstable();
        assert_eq!(agents, ["claude", "codex", "gemini", "omp", "opencode"]);

        // A different --repo can opt out of the caller's automatic updates.
        let project = home.join("target");
        fs::create_dir_all(project.join(".claude")).unwrap();
        fs::create_dir_all(project.join(".gemini")).unwrap();
        fs::write(
            project.join(".claude/settings.local.json"),
            r#"{"env":{"DISABLE_AUTOUPDATER":"1"}}"#,
        )
        .unwrap();
        fs::write(
            project.join(".gemini/settings.json"),
            r#"{"general":{"enableAutoUpdate":false,"enableAutoUpdateNotification":false}}"#,
        )
        .unwrap();
        fs::remove_file(home.join("calls")).unwrap();
        let result = launch.env("CRIT_TEST_PROJECT", project).output().unwrap();
        assert!(result.status.success(), "{result:?}");
        let calls = fs::read_to_string(home.join("calls")).unwrap();
        let mut agents: Vec<_> = calls.lines().collect();
        agents.sort_unstable();
        assert_eq!(agents, ["omp", "opencode"]);
        launch.env_remove("CRIT_TEST_PROJECT");

        // Provider settings still apply. Codex now reports the current version.
        fs::create_dir(home.join(".gemini")).unwrap();
        fs::write(
            home.join(".gemini/settings.json"),
            r#"{"general":{"enableAutoUpdate":false,"enableAutoUpdateNotification":false}}"#,
        )
        .unwrap();
        fs::remove_file(home.join("calls")).unwrap();
        let result = launch
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .env("DISABLE_UPDATES", "true")
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(fs::read_to_string(home.join("calls")).unwrap(), "omp\n");
    }

    #[test]
    fn empty_path_skips_workers_but_still_waits_for_an_active_install() {
        if let Some(home) = env::var_os("CRIT_TEST_EMPTY_PATH") {
            assert_eq!(env::var_os("PATH").unwrap(), home);
            let home = Path::new(&home);
            let idle = start(None);
            assert!(!idle.is_running() && idle.lease.is_none());

            // A worker can still start an installer after its window has gone.
            // Simulate an executable being replaced while its probe is running.
            let path = home.join("opencode");
            fs::write(
                &path,
                r#"#!/bin/sh
set -eu
case "$*" in
  --version)
    : > "$HOME/probing"
    while [ ! -e "$HOME/go" ]; do /bin/sleep 0.01; done
    echo 2.0.0-test ;;
  upgrade) : > "$HOME/updated" ;;
  *) exit 2 ;;
esac
"#,
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            let first = start(None);
            wait_for(&home.join("probing"));
            drop(first);
            fs::rename(&path, home.join("hidden")).unwrap();
            let mut waiting = start(None);
            assert!(waiting.poll().is_empty() && waiting.is_running());
            fs::rename(home.join("hidden"), &path).unwrap();
            fs::write(home.join("go"), "").unwrap();
            assert!(finish(&mut waiting).is_empty());
            assert!(home.join("updated").is_file());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "updates::tests::empty_path_skips_workers_but_still_waits_for_an_active_install",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", dir.path())
            .env("PATH", dir.path())
            .env("CRIT_TEST_EMPTY_PATH", dir.path())
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }

    #[test]
    fn missing_programs_are_silent() {
        let tools = [
            ("Absent", "/nonexistent/crit-test-tool", "update"),
            ("Also absent", "/nonexistent/crit-test-other", "upgrade"),
            // Looked up in PATH, as the real updaters are.
            ("Not on PATH", "crit-test-tool-not-on-path", "update"),
        ];
        let mut checks = Checks::spawn(&tools, UPDATE_DEADLINE);
        assert!(checks.active.is_empty());
        assert!(checks.poll().is_empty());
    }

    #[test]
    fn failed_updaters_are_reported_once() {
        let directory = tempfile::tempdir().unwrap();
        let failing = directory.path().join("failing.sh");
        fs::write(&failing, "echo refused >&2; exit 1").unwrap();
        // A program that exists but cannot run is a failure to start, not an absent tool.
        let locked = directory.path().join("locked");
        fs::write(&locked, "").unwrap();
        let tools = [
            ("Failing", "/bin/sh", failing.to_str().unwrap()),
            ("Succeeding", "true", "update"),
            ("Locked", locked.to_str().unwrap(), "update"),
        ];
        let mut checks = Checks::spawn(&tools, UPDATE_DEADLINE);
        assert_eq!(checks.active.len(), tools.len());
        let errors = finish(&mut checks);
        assert_eq!(errors.len(), 2);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("Failing") && error.contains("refused"))
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("Locked") && error.contains("Permission denied"))
        );
        assert!(checks.poll().is_empty());
    }

    #[test]
    fn updaters_run_concurrently() {
        // Each script exits only once the other has started, so running them one
        // after another would end in "peer never started" instead.
        let script = r#"d=$(dirname "$0"); : > "$0.started"
for _ in $(seq 300); do
    if [ "$(ls "$d"/*.started | wc -l)" -ge 2 ]; then echo "failed: $(basename "$0")" >&2; exit 1; fi
    sleep 0.01
done
echo "peer never started" >&2; exit 9"#;
        let directory = tempfile::tempdir().unwrap();
        let [first, second] = ["first.sh", "second.sh"].map(|name| {
            let path = directory.path().join(name);
            fs::write(&path, script).unwrap();
            path.to_str().unwrap().to_owned()
        });
        let tools = [
            ("First", "/bin/sh", first.as_str()),
            ("Second", "/bin/sh", second.as_str()),
        ];
        let mut errors = finish(&mut Checks::spawn(&tools, UPDATE_DEADLINE));
        errors.sort();
        assert_eq!(
            errors,
            [
                "First update failed: exit status: 1: failed: first.sh. Continuing with the \
                 installed version.",
                "Second update failed: exit status: 1: failed: second.sh. Continuing with the \
                 installed version.",
            ]
        );
    }

    #[test]
    fn dropping_checks_leaves_running_updaters_alone() {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("slow.sh");
        // Finishes once `go` exists, which only happens after the drop below.
        fs::write(
            &script,
            r#"d=$(dirname "$0"); : > "$d/started"
for _ in $(seq 500); do
    if [ -e "$d/go" ]; then : > "$d/finished"; exit 0; fi
    sleep 0.01
done
exit 9"#,
        )
        .unwrap();
        let tools = [("Slow", "/bin/sh", script.to_str().unwrap())];
        let checks = Checks::spawn(&tools, UPDATE_DEADLINE);
        wait_for(&directory.path().join("started"));
        drop(checks);
        fs::write(directory.path().join("go"), "").unwrap();
        wait_for(&directory.path().join("finished"));
    }

    /// Whether process `pid` still runs: it is neither gone nor dead and waiting to be reaped.
    #[cfg(target_os = "linux")]
    fn running(pid: u32) -> bool {
        // The state follows the command name, which ends at the last parenthesis.
        fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, fields)| !fields.starts_with('Z'))
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn updaters_past_the_deadline_are_stopped_with_everything_they_started() {
        let directory = tempfile::tempdir().unwrap();
        let hanging = directory.path().join("hanging.sh");
        // Records itself and a child of its own, then waits for the child, which would outlast
        // the deadline by far.
        fs::write(
            &hanging,
            r#"d=$(dirname "$0"); sleep 60 & echo $! > "$d/child"; echo $$ > "$d/updater"; wait"#,
        )
        .unwrap();
        let tools = [
            ("Hanging", "/bin/sh", hanging.to_str().unwrap()),
            // Found in PATH, as the real updaters are, and done well within the deadline.
            ("Quick", "true", "update"),
        ];
        let mut checks = Checks::spawn(&tools, Duration::from_secs(1));
        assert_eq!(checks.active.len(), 2);
        assert_eq!(
            finish(&mut checks),
            ["Hanging update timed out after 1 second. Continuing with the installed version."]
        );
        for process in ["updater", "child"] {
            let pid = fs::read_to_string(directory.path().join(process)).unwrap();
            let pid = pid.trim().parse().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while running(pid) {
                assert!(
                    Instant::now() < deadline,
                    "the {process} outlived the deadline"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn ending_like_a_timeout_before_the_deadline_is_a_plain_failure() {
        // The watchdog passes on the updater's exit status or terminating signal.
        let directory = tempfile::tempdir().unwrap();
        let exiting = directory.path().join("exiting.sh");
        fs::write(&exiting, "exit 124").unwrap();
        let killed = directory.path().join("killed.sh");
        fs::write(&killed, "kill -KILL $$").unwrap();
        let tools = [
            ("Exiting", "/bin/sh", exiting.to_str().unwrap()),
            ("Killed", "/bin/sh", killed.to_str().unwrap()),
        ];
        let mut errors = finish(&mut Checks::spawn(&tools, UPDATE_DEADLINE));
        errors.sort();
        assert_eq!(
            errors,
            [
                "Exiting update failed: exit status: 124. Continuing with the installed version.",
                "Killed update failed: signal: 9 (SIGKILL). Continuing with the installed version.",
            ]
        );
    }

    #[test]
    fn opencode_with_install_disabled_checks_releases_and_only_reports() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("opencode.json"), r#"{"autoupdate":false}"#).unwrap();
        let mode = policy::opencode_in(dir.path()).unwrap();
        let binary = dir.path().join("opencode");
        fs::write(
            &binary,
            r#"#!/bin/sh
case "$*" in
  --version) if [ -f "$0.upgraded" ]; then echo 2.4.3; else echo 2.4.2; fi ;;
  "upgrade 2.4.3") : > "$0.upgraded" ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let platform = platform_package(env::consts::OS, env::consts::ARCH);
        let requests = std::cell::RefCell::new(Vec::new());
        let release = |url: &str| {
            requests.borrow_mut().push(url.to_owned());
            Ok(if url.ends_with("/latest") {
                serde_json::json!({"name":OPENCODE_PACKAGE, "version":"2.4.3","optionalDependencies":{&platform:"2.4.3"}})
            } else {
                serde_json::json!({"name":platform,"version":"2.4.3"})
            })
        };
        let lease = UpdateLease::test();
        let result = check_opencode(&lease, &binary, mode, release).unwrap();
        assert!(matches!(result, Check::Available(s) if s.contains("opencode upgrade 2.4.3")));
        assert_eq!(requests.borrow().len(), 2);
        assert!(!binary.with_extension("upgraded").exists());
        check_opencode(&lease, &binary, Some(policy::OpenCode::NoNetwork), |_| {
            panic!("unexpected network request")
        })
        .unwrap();
        check_opencode(&lease, &binary, Some(policy::OpenCode::Auto), release).unwrap();
        assert!(binary.with_extension("upgraded").exists());
    }

    #[test]
    fn stable_opencode_only_offers_and_installs_newer_stable_releases_in_its_major() {
        let directory = tempfile::tempdir().unwrap();
        let updater = directory.path().join("updater");
        fs::write(
            &updater,
            r#"#!/bin/sh
if [ "$*" = --version ]; then echo 2.2.0+local; else : > "$0.installed"; fi
"#,
        )
        .unwrap();
        fs::set_permissions(&updater, fs::Permissions::from_mode(0o755)).unwrap();
        let lease = UpdateLease::test();
        for candidate in ["2.2.0", "2.2.0+rebuilt", "2.1.9", "3.0.0", "2.3.0-rc.1"] {
            for mode in [policy::OpenCode::Auto, policy::OpenCode::Notify] {
                let result = check_opencode(&lease, &updater, Some(mode), |url| {
                    assert!(url.ends_with("/latest"));
                    Ok(serde_json::json!({"name": OPENCODE_PACKAGE, "version": candidate}))
                })
                .unwrap();
                assert!(matches!(result, Check::Ready), "{candidate} {mode:?}");
            }
        }
        assert!(!updater.with_extension("installed").exists());
    }

    #[test]
    fn npm_release_metadata_requires_matching_v2_launcher_and_platform_versions() {
        assert_eq!(
            platform_package("macos", "aarch64"),
            "@opencode/cli-darwin-arm64"
        );
        let mut metadata = serde_json::json!({
            "name": "@opencode/cli",
            "version": "2.2.0",
            "optionalDependencies": { "@opencode/cli-linux-x64": "2.2.0" }
        });
        let package = platform_package("linux", "x86_64");
        assert!(check_platform_dependency(&metadata, &package).is_ok());
        let arm_package = platform_package("linux", "aarch64");
        assert!(check_platform_dependency(&metadata, &arm_package).is_err());
        metadata["optionalDependencies"]["@opencode/cli-linux-arm64"] = "2.2.0".into();
        assert!(check_platform_dependency(&metadata, &arm_package).is_ok());
        metadata["optionalDependencies"]["@opencode/cli-linux-x64"] = "2.1.0".into();
        assert!(check_platform_dependency(&metadata, &package).is_err());
        metadata["optionalDependencies"] = serde_json::json!({});
        assert!(check_platform_dependency(&metadata, &package).is_err());
        metadata["name"] = "unrelated-package".into();
        assert!(release_version(&metadata, OPENCODE_PACKAGE).is_err());

        let mut platform = serde_json::json!({
            "name": "@opencode/cli-linux-x64",
            "version": "2.2.0"
        });
        assert_eq!(
            release_version(&platform, &package).unwrap(),
            Version::parse("2.2.0").unwrap()
        );
        platform["version"] = serde_json::Value::Null;
        assert!(release_version(&platform, &package).is_err());
        platform["version"] = "2.2.0\nunexpected output".into();
        assert!(release_version(&platform, &package).is_err());
    }

    #[test]
    fn installed_npm_manifest_reads_symlinked_exe_without_starting_runtime() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory
            .path()
            .join(".local/lib/node_modules/@opencode/cli");
        fs::create_dir_all(root.join("bin")).unwrap();
        let binary = root.join("bin/opencode.exe");
        fs::write(
            &binary,
            "not an executable: version lookup must not run this",
        )
        .unwrap();
        let manifest = root.join("package.json");
        let mut package = serde_json::json!({
            "name": "@opencode/cli",
            "version": "2.2.0",
            "bin": {
                "opencode": "./bin/opencode.exe",
                "opencode2": "./bin/opencode.exe"
            },
            "optionalDependencies": { "@opencode/cli-linux-x64": "2.2.0" }
        });
        fs::write(&manifest, package.to_string()).unwrap();
        let link = directory.path().join(".local/bin/opencode");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&binary, &link).unwrap();
        assert_eq!(
            installed_version(&link).unwrap(),
            Version::parse("2.2.0").unwrap()
        );

        fs::write(root.join("bin/other.exe"), "").unwrap();
        package["bin"]["opencode"] = "./bin/other.exe".into();
        fs::write(&manifest, package.to_string()).unwrap();
        assert!(package_version(&link, OPENCODE_PACKAGE, "opencode").is_none());
        package["bin"]["opencode"] = "./bin/opencode.exe".into();
        package["name"] = "unrelated-package".into();
        fs::write(&manifest, package.to_string()).unwrap();
        assert!(package_version(&link, OPENCODE_PACKAGE, "opencode").is_none());
        package["name"] = "@opencode/cli".into();
        package["version"] = "2.2.0\nunexpected output".into();
        fs::write(&manifest, package.to_string()).unwrap();
        assert!(package_version(&link, OPENCODE_PACKAGE, "opencode").is_none());
    }

    #[test]
    fn standalone_v2_version_output_is_understood() {
        assert_eq!(
            parse_version("opencode v2.2.0\n").unwrap(),
            Version::new(2, 2, 0)
        );
        assert!(parse_version("opencode v2.2.0\nunexpected output").is_err());
    }
}
