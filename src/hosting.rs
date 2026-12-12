//! Profile-specific repository browsing. The provider CLIs handle their own credentials.
//! No network work runs at startup or while browsing local files.
mod checkout;
pub(crate) use checkout::{after_handoff, origin, publish};

use crate::{event::Event, settings::Settings};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs,
    io::{Read, Seek},
    os::unix::{
        fs::{DirBuilderExt, FileExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Weak, mpsc::SyncSender},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Provider {
    GitHub,
    GitLab,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub(crate) struct Account {
    pub host: String,
    pub user: String,
}

impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::GitLab => "GitLab",
        }
    }

    fn cli_name(self) -> &'static str {
        match self {
            Self::GitHub => "gh",
            Self::GitLab => "glab",
        }
    }

    fn directory(self) -> Result<PathBuf> {
        Ok(Settings::path()?.with_file_name(self.label().to_ascii_lowercase()))
    }

    pub(crate) fn server(self, input: &str) -> Result<String> {
        let input = input.trim().trim_end_matches('/');
        let host = input
            .strip_prefix("https://")
            .unwrap_or(input)
            .to_ascii_lowercase();
        match self {
            Self::GitHub if matches!(host.as_str(), "" | "github.com") => {
                Ok("github.com".to_owned())
            }
            Self::GitLab if host.is_empty() => Ok("gitlab.com".to_owned()),
            Self::GitLab if host != "github.com" && valid_host(&host) => Ok(host),
            _ => bail!("Enter the server hostname, such as gitlab.example.com"),
        }
    }

    fn account(self) -> Result<Option<Account>> {
        let path = self.directory()?.join("account.json");
        let data = match fs::read(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            value => value?,
        };
        let account: Account = serde_json::from_slice(&data)?;
        ensure!(
            self.server(&account.host)? == account.host && valid_part(&account.user),
            "Invalid account"
        );
        Ok(Some(account))
    }

    fn profile(self, command: &mut Command) -> Result<()> {
        for var in [
            "SSH_ASKPASS",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GITHUB_ENTERPRISE_TOKEN",
            "GH_HOST",
            "GH_REPO",
            "GH_DEBUG",
            "GH_FORCE_TTY",
            "GH_PAGER",
            "GH_PROMPT_DISABLED",
            "GITLAB_TOKEN",
            "GITLAB_ACCESS_TOKEN",
            "OAUTH_TOKEN",
            "CI_JOB_TOKEN",
            "GITLAB_CI",
            "GITLAB_HOST",
            "GITLAB_URI",
            "GL_HOST",
            "GITLAB_REPO",
            "GITLAB_API_HOST",
            "GLAB_API_PROTOCOL",
            "API_PROTOCOL",
            "GLAB_ENABLE_CI_AUTOLOGIN",
            "CI",
        ] {
            command.env_remove(var);
        }
        command
            .env(
                match self {
                    Self::GitHub => "GH_CONFIG_DIR",
                    Self::GitLab => "GLAB_CONFIG_DIR",
                },
                self.directory()?,
            )
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GLAB_CHECK_UPDATE", "false")
            .env("NO_COLOR", "1")
            .env("GIT_ASKPASS", "")
            .env("GIT_TERMINAL_PROMPT", "0");
        Ok(())
    }

    fn command(self, args: &[&str]) -> Result<Command> {
        let dir = self.directory()?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let mut command = Command::new(self.cli_name());
        self.profile(&mut command)?;
        command.current_dir(dir).args(args).stdin(Stdio::null());
        Ok(command)
    }

    fn login(self, host: &str) -> Result<Command> {
        let mut command = self.command(&[
            "auth",
            "login",
            "--hostname",
            host,
            "--git-protocol",
            "https",
        ])?;
        match self {
            Self::GitHub => command.args(["--web", "--skip-ssh-key"]),
            Self::GitLab => command.arg("--device"),
        };
        Ok(command)
    }

    fn cli_error(self) -> String {
        format!(
            "Install {} CLI ({}) to sign in",
            self.label(),
            self.cli_name()
        )
    }

    pub fn cli(self, args: &[OsString]) -> Result<()> {
        let operation = args.first().map_or(Some("status"), |s| s.to_str());
        let dir = self.directory()?;
        let record = dir.join("account.json");
        match operation {
            Some("login") if args.len() <= 1 + usize::from(self == Self::GitLab) => {
                let host = self.server(
                    args.get(1)
                        .map_or(Some(""), |arg| arg.to_str())
                        .context("Invalid hostname")?,
                )?;
                eprintln!(
                    "Handoffs push committed changes on matching tracked {} branches.",
                    self.label()
                );
                let result = self
                    .login(&host)?
                    .status()
                    .with_context(|| self.cli_error())?;
                ensure!(result.success(), "{} login failed", self.label());
                let account = Client(None).save_login(self, host)?;
                println!("Signed in as {} on {}", account.user, account.host);
            }
            Some(operation @ ("status" | "logout")) if args.len() <= 1 => {
                let Some(account) = self.account()? else {
                    println!("Signed out of {} in this Crit profile", self.label());
                    return Ok(());
                };
                if operation == "logout" {
                    let result = self
                        .command(&["auth", "logout", "--hostname", &account.host])?
                        .status()
                        .with_context(|| self.cli_error())?;
                    ensure!(result.success(), "Logout failed");
                    fs::remove_file(record)?;
                    let _ = fs::remove_file(dir.join("last-sync"));
                } else {
                    println!("{} on {}", account.user, account.host);
                    if let Ok(last) = fs::read_to_string(dir.join("last-sync")) {
                        println!("{}", last.trim_end());
                    }
                }
            }
            _ => bail!(
                "usage: crit {} [login{}|status|logout]",
                self.label().to_ascii_lowercase(),
                if self == Self::GitLab { " [HOST]" } else { "" }
            ),
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Operation {
    Locate,
    Browse,
    Clone { make_default: bool },
}

pub(crate) struct Destination {
    pub repository: String,
    pub account: Account,
    pub parent: PathBuf,
    pub folders: Vec<PathBuf>,
    pub error: Option<String>,
}

pub(crate) enum Task {
    List,
    Login(String),
    Open {
        operation: Operation,
        root: PathBuf,
        repository: String,
        account: Account,
    },
}

pub(crate) enum Update {
    SignIn,
    Code(String),
    Repositories {
        account: Account,
        names: Vec<PathBuf>,
    },
    Destination(Box<Destination>),
    Opened(PathBuf),
    Error(String),
}

// Dropping the picker or switching sources invalidates its request, including any
// late replies still in the event queue.
pub(crate) fn start(provider: Provider, task: Task, request: Weak<()>, tx: &SyncSender<Event>) {
    let events = tx.clone();
    let token = request.clone();
    let started = thread::Builder::new()
        .name("repository-picker".into())
        .spawn(move || {
            let send = |update| {
                if token.strong_count() != 0 {
                    let _ = events.send(Event::Hosting {
                        request: token.clone(),
                        update,
                    });
                }
            };
            let client = Client(Some(&token));
            let result = match task {
                Task::Open {
                    operation,
                    root,
                    repository,
                    account,
                } => client.open(provider, operation, root, repository, account),
                task => client.repositories(provider, task, send),
            };
            send(result.unwrap_or_else(|error| Update::Error(error.to_string())));
        });
    if started.is_err() {
        let _ = tx.send(Event::Hosting {
            request,
            update: Update::Error("Could not start repository search".into()),
        });
    }
}

struct Client<'a>(Option<&'a Weak<()>>);

impl Client<'_> {
    fn cancelled(&self) -> bool {
        self.0.is_some_and(|request| request.strong_count() == 0)
    }

    // Capture to unlinked files so a large list cannot block on a full pipe. Login is
    // the only command whose progress is shown, and only the device code is exposed.
    fn run(
        &self,
        command: &mut Command,
        operation: &str,
        seconds: u64,
        mut login: Option<&dyn Fn(Update)>,
    ) -> Result<String> {
        ensure!(!self.cancelled(), "Cancelled");
        let mut stdout = tempfile::tempfile()?;
        let stderr = tempfile::tempfile()?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .process_group(0)
            .spawn()
            .with_context(|| match command.get_program().to_str() {
                Some("gh") => Provider::GitHub.cli_error(),
                Some("glab") => Provider::GitLab.cli_error(),
                _ => "Cannot run Git".to_owned(),
            })?;
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if self.cancelled() || Instant::now() >= deadline {
                // The child is still unreaped, so the process group ID cannot be reused.
                unsafe {
                    libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
                }
                let _ = child.wait();
                bail!("{operation} timed out");
            }
            if let Some(send) = login {
                let mut bytes = [0; 4096];
                let mut n = stderr.read_at(&mut bytes, 0).unwrap_or(0);
                n += stdout.read_at(&mut bytes[n..], 0).unwrap_or(0);
                if let Some(code) = device_code(&bytes[..n]) {
                    send(Update::Code(code));
                    login = None;
                }
            }
            thread::sleep(Duration::from_millis(40));
        };
        // Remote diagnostics can contain credentials. Keep those out of the UI and logs.
        ensure!(status.success(), "{operation} failed");
        ensure!(
            stdout.metadata()?.len() <= 64 * 1024 * 1024,
            "Provider response too large"
        );
        stdout.rewind()?;
        let mut output = String::new();
        stdout.read_to_string(&mut output)?;
        Ok(output)
    }

    fn save_login(&self, provider: Provider, host: String) -> Result<Account> {
        #[derive(Deserialize)]
        struct User {
            #[serde(alias = "username")]
            login: String,
        }
        let mut command = provider.command(&["api", "--hostname", &host, "user"])?;
        let output = self.run(&mut command, "Account check", 15, None)?;
        let user = serde_json::from_str::<User>(&output)?.login;
        ensure!(valid_part(&user), "Invalid account");
        let account = Account { user, host };
        let dir = provider.directory()?;
        let file = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(file.as_file(), &account)?;
        file.persist(dir.join("account.json"))?;
        let _ = fs::remove_file(dir.join("last-sync"));
        Ok(account)
    }

    fn repositories(
        &self,
        provider: Provider,
        task: Task,
        send: impl Fn(Update),
    ) -> Result<Update> {
        let account = if let Task::Login(input) = task {
            let host = provider.server(&input)?;
            self.run(&mut provider.login(&host)?, "Login", 900, Some(&send))?;
            self.save_login(provider, host)?
        } else if let Some(account) = provider.account()? {
            account
        } else {
            return Ok(Update::SignIn);
        };
        let endpoint = match provider {
            Provider::GitHub => {
                "user/repos?per_page=100&sort=pushed&affiliation=owner,collaborator,organization_member"
            }
            Provider::GitLab => {
                "projects?membership=true&per_page=100&order_by=last_activity_at&simple=true"
            }
        };
        let mut command =
            provider.command(&["api", "--hostname", &account.host, "--paginate", endpoint])?;
        let output = self.run(&mut command, "Loading repositories", 90, None)?;
        let names = repositories(provider, &output)?;
        Ok(Update::Repositories { account, names })
    }
}

// gh prints one array per page. glab can also emit one combined array.
fn repositories(provider: Provider, output: &str) -> Result<Vec<PathBuf>> {
    #[derive(Deserialize)]
    struct Repository {
        #[serde(alias = "path_with_namespace")]
        full_name: String,
    }
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    for page in serde_json::Deserializer::from_str(output).into_iter::<Vec<Repository>>() {
        for repo in page.context("Invalid repository list")? {
            let name = repo.full_name;
            if valid_repository(provider, &name) && seen.insert(name.to_ascii_lowercase()) {
                result.push(name.into());
            }
        }
    }
    Ok(result)
}

fn device_code(bytes: &[u8]) -> Option<String> {
    let code = bytes
        .split(|b| !b.is_ascii_alphanumeric() && *b != b'-')
        .find(|word| {
            (word.len() == 8 || word.len() == 9 && word[4] == b'-')
                && word.iter().enumerate().all(|(i, b)| {
                    b.is_ascii_uppercase() || b.is_ascii_digit() || (word.len() == 9 && i == 4)
                })
        })?;
    Some(std::str::from_utf8(code).ok()?.to_owned())
}

fn valid_host(name: &str) -> bool {
    let hostname = match name.split_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok_and(|p| p > 0) => host,
        _ => name,
    };
    hostname.len() <= 253
        && hostname.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn valid_part(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.eq_ignore_ascii_case(".git")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn valid_repository(provider: Provider, name: &str) -> bool {
    name.contains('/')
        && (provider == Provider::GitLab || name.split('/').count() == 2)
        && name.split('/').all(valid_part)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_repository_names_in_the_signed_in_namespace_format_are_usable() {
        let data = r#"[{"full_name":"team/app"},{"full_name":"../other"},{"full_name":"/tmp/x"}]
            [{"full_name":"Team/App"},{"full_name":"team/group/app"},{"full_name":"other/app"},{"full_name":"a/.git"}]"#;
        assert_eq!(
            repositories(Provider::GitHub, data).unwrap(),
            [PathBuf::from("team/app"), PathBuf::from("other/app")]
        );
        let nested =
            r#"[{"path_with_namespace":"team/subgroup/app"},{"path_with_namespace":"a/../other"}]"#;
        assert_eq!(
            repositories(Provider::GitLab, nested).unwrap(),
            [PathBuf::from("team/subgroup/app")]
        );
    }

    #[test]
    fn gitlab_accepts_a_company_host_but_never_a_path_or_credentials() {
        assert_eq!(
            Provider::GitLab
                .server("https://GitLab.example.org:443/")
                .unwrap(),
            "gitlab.example.org:443"
        );
        assert_eq!(Provider::GitLab.server("").unwrap(), "gitlab.com");
        for value in [
            "--web",
            "account:token@example.org",
            "http://plain",
            "../host",
            "gitlab.example.org/group",
            "github.com",
            "host:0",
        ] {
            assert!(Provider::GitLab.server(value).is_err(), "{value}");
        }
    }
}
