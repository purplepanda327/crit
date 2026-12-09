mod codex;
mod policy;
mod watchdog;
pub(crate) use watchdog::run as watchdog;

use crate::{intent::Agent, settings::Settings};
use anyhow::{Context, Result};
use semver::Version;
#[cfg(target_os = "linux")]
use std::process::Command;
use std::{
    env,
    ffi::{CString, OsStr},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::unix::{
        ffi::OsStrExt,
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, ExitStatus, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

const TOOLS: [Agent; 4] = [Agent::Codex, Agent::OpenCode, Agent::Claude, Agent::Gemini];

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

impl UpdateProcess {
    /// Installers get their own watchdog, which outlives the Crit window.
    #[cfg(test)]
    fn spawn(program: &str, argument: &str, deadline: Duration) -> Result<Option<Self>> {
        let Some(path) = locate(program).with_context(|| format!("find {program}"))? else {
            return Ok(None);
        };
        Self::spawn_at(&path, &[argument], deadline).map(Some)
    }

    fn spawn_at(path: &Path, arguments: &[impl AsRef<OsStr>], deadline: Duration) -> Result<Self> {
        Self::supervised(path, arguments, deadline, STOP_GRACE, None)
    }

    fn probe(path: &Path, arguments: &[impl AsRef<OsStr>]) -> Result<Self> {
        Self::supervised(path, arguments, CHECK_DEADLINE, Duration::ZERO, None)
    }

    /// A package manager can emit warnings on stderr alongside valid JSON on stdout.
    fn probe_json(path: &Path, arguments: &[&str]) -> Result<serde_json::Value> {
        let mut stdout = tempfile::tempfile()?;
        Self::supervised(
            path,
            arguments,
            CHECK_DEADLINE,
            Duration::ZERO,
            Some(stdout.try_clone()?),
        )?
        .wait()?;
        anyhow::ensure!(
            stdout.metadata()?.len() <= 1024 * 1024,
            "package metadata too large"
        );
        stdout.rewind()?;
        serde_json::from_reader(stdout).context("read package metadata")
    }

    fn supervised(
        path: &Path,
        arguments: &[impl AsRef<OsStr>],
        deadline: Duration,
        grace: Duration,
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
        #[cfg(target_os = "linux")]
        let mut command = if let Some(timeout) = locate("timeout").ok().flatten() {
            let mut command = Command::new(timeout);
            if grace.is_zero() {
                command.arg("--signal=KILL");
            } else {
                command.arg(format!("--kill-after={}s", grace.as_secs_f64()));
            }
            command.arg(format!("{}s", deadline.as_secs_f64()));
            command
        } else {
            let mut command = Command::new("/proc/self/exe");
            command.args([
                "__update-watchdog",
                &deadline.as_millis().to_string(),
                &grace.as_millis().to_string(),
            ]);
            command
        };
        #[cfg(not(target_os = "linux"))]
        let mut command = watchdog::command(deadline, grace, path, arguments)?;
        #[cfg(target_os = "linux")]
        command.arg(path).args(arguments);
        let output = tempfile::tempfile().context("capture updater output")?;
        let started = Instant::now();
        let child = command
            .stdin(Stdio::null())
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

    /// `None` while the updater runs; its outcome once it has exited.
    fn poll(&mut self) -> Option<Result<(), Failure>> {
        let status = match self.child.try_wait() {
            Ok(None) => return None,
            Ok(Some(status)) => status,
            Err(error) => return Some(Err(Failure::Error(error.to_string()))),
        };
        Some(self.outcome(status))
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
        // How `timeout` ends at the deadline: exit status 124 once the updater has stopped or,
        // when it had to be killed, 137, or SIGKILL itself where `timeout` kills its whole
        // process group, itself included, as GNU's does. Before the deadline, these statuses are
        // the updater's own.
        if self.started.elapsed() >= self.deadline
            && (matches!(status.code(), Some(124 | 137)) || status.signal() == Some(libc::SIGKILL))
        {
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
    Running(UpdateProcess),
    Ready,
    Available(String),
    Missing,
}

/// Background release checks and the installers they start. Dropping this never interrupts an
/// installer; its separate watchdog still holds it to the deadline.
#[derive(Default)]
pub struct Checks {
    pending: Option<mpsc::Receiver<(&'static str, Result<Check, String>)>>,
    updaters: Vec<(String, Result<UpdateProcess, String>)>,
}

/// Checks every owning-window launch, without waiting for either the network or an agent runtime.
/// Other windows leave the installed tools alone.
pub fn start(owns_workspace: bool, settings: &Settings) -> Checks {
    if !owns_workspace || !TOOLS.iter().any(|agent| settings.allows(*agent)) {
        return Checks::default();
    }
    let (tx, rx) = mpsc::channel();
    let mut checks = Checks {
        pending: Some(rx),
        ..Checks::default()
    };
    for agent in TOOLS {
        if !settings.allows(agent) {
            continue;
        }
        let (name, program) = (agent.label(), agent.as_str());
        let tx = tx.clone();
        if let Err(error) = std::thread::Builder::new()
            .name(format!("{program}-update"))
            .spawn(move || {
                let outcome = check_and_update(agent).map_err(|error| format!("{error:#}"));
                let _ = tx.send((name, outcome));
            })
        {
            checks
                .updaters
                .push((name.to_owned(), Err(error.to_string())));
        }
    }
    checks
}

impl Checks {
    /// Startup may launch agents only after every version check and installer has finished.
    pub fn is_running(&self) -> bool {
        self.pending.is_some() || !self.updaters.is_empty()
    }

    #[cfg(test)]
    /// Starts each of `tools`, held to `deadline`.
    fn spawn(tools: &[(&str, &str, &str)], deadline: Duration) -> Self {
        let updaters = tools
            .iter()
            .filter_map(|&(name, program, argument)| {
                let process = match UpdateProcess::spawn(program, argument, deadline) {
                    Ok(Some(process)) => Ok(process),
                    // Not installed: nothing to update, nothing to report.
                    Ok(None) => return None,
                    Err(error) => Err(format!("{error:#}")),
                };
                Some((name.to_owned(), process))
            })
            .collect();
        Self {
            updaters,
            pending: None,
        }
    }

    /// New update notices and failures. Successful installs are silent.
    pub fn poll(&mut self) -> Vec<String> {
        let mut messages = Vec::new();
        while let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok((name, Ok(Check::Running(process)))) => {
                    self.updaters.push((name.to_owned(), Ok(process)));
                }
                Ok((_, Ok(Check::Available(message)))) => messages.push(message),
                Ok((_, Ok(Check::Ready | Check::Missing))) => {}
                Ok((name, Err(error))) => {
                    self.updaters.push((name.to_owned(), Err(error)));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => self.pending = None,
            }
        }
        self.updaters.retain_mut(|(name, process)| {
            let outcome = match process {
                Ok(process) => match process.poll() {
                    None => return true,
                    Some(outcome) => outcome,
                },
                Err(error) => Err(Failure::Error(std::mem::take(error))),
            };
            let failure = match outcome {
                Ok(()) => return false,
                Err(Failure::TimedOut(deadline)) => {
                    format!("timed out after {}", in_words(deadline))
                }
                Err(Failure::Error(detail)) => format!("failed: {detail}"),
            };
            messages.push(format!(
                "{name} update {failure}. Continuing with the installed version."
            ));
            false
        });
        messages
    }
}

fn check_and_update(agent: Agent) -> Result<Check> {
    let program = agent.as_str();
    let Some(path) = locate(program).with_context(|| format!("find {program}"))? else {
        return Ok(Check::Missing);
    };
    match agent {
        Agent::Codex => codex::check(&path),
        Agent::Claude | Agent::Gemini => policy::check_managed(agent, &path),
        Agent::OpenCode => check_opencode(&path, policy::opencode()?, release_json),
        _ => Ok(Check::Ready),
    }
}

fn check_opencode(
    path: &Path,
    policy: Option<policy::OpenCode>,
    release: impl Fn(&str) -> Result<serde_json::Value>,
) -> Result<Check> {
    if matches!(
        policy,
        Some(policy::OpenCode::Auto | policy::OpenCode::NoNetwork)
    ) {
        return Ok(Check::Ready);
    }
    let argument = "upgrade";
    let installed = installed_version(path)?;
    if installed.major != 2 || !installed.pre.is_empty() {
        if policy.is_some() {
            return Ok(Check::Ready); // OpenCode checks its own preview channel.
        }
        // Custom builds and preview versions do not identify an npm dist-tag. Let the native
        // updater resolve their channel rather than guessing or moving them to stable.
        return UpdateProcess::spawn_at(path, &[argument], UPDATE_DEADLINE).map(Check::Running);
    }
    let metadata = release("https://registry.npmjs.org/@opencode%2Fcli/latest")?;
    let published = release_version(&metadata, OPENCODE_PACKAGE)?;
    if published.major == installed.major && published.cmp_precedence(&installed).is_gt() {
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
        if matches!(
            policy,
            Some(policy::OpenCode::Notify | policy::OpenCode::Disable)
        ) {
            return Ok(Check::Available(format!(
                "OpenCode {published} is available (installed {installed}). Run `opencode upgrade {published}` to install it."
            )));
        }
    }
    update_if_newer(path, argument, &installed, &published)
        .map(|process| process.map_or(Check::Ready, Check::Running))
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
    let mut process = UpdateProcess::probe(path, &["--version"])?;
    process.wait().context("read installed version")?;
    let output = process.diagnostic()?;
    parse_version(output.strip_prefix("codex-cli ").unwrap_or(&output))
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

fn update_if_newer(
    path: &Path,
    argument: &str,
    installed: &Version,
    published: &Version,
) -> Result<Option<UpdateProcess>> {
    if published.major != installed.major || !published.cmp_precedence(installed).is_gt() {
        return Ok(None);
    }
    // Pin the version we compared. The native installer still selects its installation method
    // and registry, but cannot downgrade or cross a major if its feed changes during the check.
    let target = published.to_string();
    UpdateProcess::spawn_at(path, &[argument, &target], UPDATE_DEADLINE).map(Some)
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
    fn missing_programs_are_silent() {
        let tools = [
            ("Absent", "/nonexistent/crit-test-tool", "update"),
            ("Also absent", "/nonexistent/crit-test-other", "upgrade"),
            // Looked up in PATH, as the real updaters are.
            ("Not on PATH", "crit-test-tool-not-on-path", "update"),
        ];
        let mut checks = Checks::spawn(&tools, UPDATE_DEADLINE);
        assert!(checks.updaters.is_empty());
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
        assert_eq!(checks.updaters.len(), tools.len());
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
        assert_eq!(checks.updaters.len(), 2);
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
        // `timeout` passes the updater's exit status on, and dies of the signal that killed it.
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
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 2.4.2; else : > \"$0.upgraded\"; fi\n",
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let platform = platform_package(env::consts::OS, env::consts::ARCH);
        let requests = std::cell::RefCell::new(Vec::new());
        let result = check_opencode(&binary, mode, |url| {
            requests.borrow_mut().push(url.to_owned());
            Ok(if url.ends_with("/latest") {
                serde_json::json!({"name":OPENCODE_PACKAGE, "version":"2.4.3","optionalDependencies":{&platform:"2.4.3"}})
            } else {
                serde_json::json!({"name":platform,"version":"2.4.3"})
            })
        }).unwrap();
        assert!(matches!(result, Check::Available(s) if s.contains("opencode upgrade 2.4.3")));
        assert_eq!(requests.into_inner().len(), 2);
        assert!(!binary.with_extension("upgraded").exists());
        for policy in [policy::OpenCode::NoNetwork, policy::OpenCode::Auto] {
            assert!(matches!(
                check_opencode(&binary, Some(policy), |_| panic!(
                    "unexpected network request"
                ))
                .unwrap(),
                Check::Ready
            ));
        }
    }

    #[test]
    fn current_newer_installed_or_other_major_never_starts_an_upgrade() {
        let directory = tempfile::tempdir().unwrap();
        let updater = directory.path().join("updater");
        fs::write(
            &updater,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.installed\"\n",
        )
        .unwrap();
        fs::set_permissions(&updater, fs::Permissions::from_mode(0o755)).unwrap();
        let installed = Version::parse("2.2.0+local").unwrap();
        for candidate in ["2.2.0", "2.2.0+rebuilt", "2.1.9", "3.0.0"] {
            assert!(
                update_if_newer(
                    &updater,
                    "upgrade",
                    &installed,
                    &Version::parse(candidate).unwrap()
                )
                .unwrap()
                .is_none(),
                "{candidate}"
            );
        }
        assert!(!updater.with_extension("installed").exists());

        let mut upgrade = update_if_newer(
            &updater,
            "upgrade",
            &installed,
            &Version::parse("2.2.1").unwrap(),
        )
        .unwrap()
        .unwrap();
        upgrade.wait().unwrap();
        assert_eq!(
            fs::read(updater.with_extension("installed")).unwrap(),
            b"upgrade\n2.2.1\n"
        );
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
