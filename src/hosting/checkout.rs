use super::*;
use crate::worktree::{self, git};
use rustix::fs::{CWD, RenameFlags, renameat_with};

#[derive(PartialEq, Eq, Debug)]
struct Remote {
    host: String,
    name: String,
}

impl Remote {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim_end_matches('/');
        let (host, path) = if let Some(ssh) = raw.strip_prefix("git@") {
            ssh.split_once(':')?
        } else {
            raw.strip_prefix("https://")
                .or_else(|| raw.strip_prefix("ssh://git@"))?
                .split_once('/')?
        };
        let name = path.strip_suffix(".git").unwrap_or(path);
        if !valid_host(host) || !valid_repository(Provider::GitLab, name) {
            return None;
        }
        Some(Self {
            host: host.to_ascii_lowercase(),
            name: name.to_ascii_lowercase(),
        })
    }

    fn read(path: &Path, push: bool) -> Option<Self> {
        let mut command = git(path);
        command.args(["remote", "get-url", "--all"]);
        if push {
            command.arg("--push");
        }
        let output = command.arg("origin").output().ok()?;
        if !output.status.success() {
            return None;
        }
        Self::parse(std::str::from_utf8(&output.stdout).ok()?.trim_end())
    }

    fn url(&self) -> String {
        format!("https://{}/{}.git", self.host, self.name)
    }

    fn provider(&self, work: bool) -> Option<Provider> {
        if self.host == "github.com" {
            (!work).then_some(Provider::GitHub)
        } else {
            Some(Provider::GitLab)
        }
    }
}

/// A fork may have exactly the same root commit as its upstream. Compare a digest
/// of the provider path, never transmitting a URL, credential, or private host.
pub(crate) fn origin(path: &Path) -> Option<String> {
    let remote = Remote::read(path, false)?;
    if remote.host != "github.com"
        && remote.host != "gitlab.com"
        && Provider::GitLab.account().ok().flatten()?.host != remote.host
    {
        return None;
    }
    Some(worktree::digest(remote.url().as_bytes()))
}

/// Explicitly selected peers compare private origins even without a provider
/// login. A local clone's source directory is not a portable server identity.
pub(crate) fn sync_origin(path: &Path) -> Result<Option<String>> {
    let urls = git(path)
        .args(["config", "--get-all", "remote.origin.url"])
        .output()?;
    if urls.status.code() == Some(1) {
        return Ok(None);
    }
    ensure!(urls.status.success(), "Cannot check Git origin");
    let urls = git(path)
        .args(["remote", "get-url", "--all", "origin"])
        .output()?;
    let raw = std::str::from_utf8(&urls.stdout)?.trim_end_matches('\n');
    ensure!(
        urls.status.success() && !raw.is_empty() && !raw.contains(['\n', '\r']),
        "Ambiguous Git origin"
    );
    if !raw.contains(':') || raw.starts_with("file:///") {
        return Ok(None);
    }
    let remote = Remote::parse(raw).context("Unsupported Git origin")?;
    Ok(Some(worktree::digest(remote.url().as_bytes())))
}

fn tracked(path: &Path) -> Option<String> {
    let value = |args: &[&str]| {
        let output = git(path).args(args).output().ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8(output.stdout).ok())?
            .map(|v| v.trim_end().to_owned())
    };
    let branch = value(&["symbolic-ref", "-q", "--short", "HEAD"])?;
    let upstream = value(&["rev-parse", "--symbolic-full-name", "@{upstream}"])?;
    (upstream == format!("refs/remotes/origin/{branch}")).then_some(branch)
}

fn clean(path: &Path) -> bool {
    git(path)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.is_empty())
}

impl Provider {
    /// Use the profile's credential helper for this one HTTPS host and command.
    /// Ignore global credential helpers, never put tokens on argv or in a clone.
    fn transport(self, cwd: &Path, remote: &Remote, push: bool) -> Result<Command> {
        let url = remote.url();
        // A Git URL rewrite must not redirect a publication to another project.
        if push {
            // ls-remote expands insteadOf, but only a push sees pushInsteadOf.
            let rules = git(cwd)
                .args(["config", "-z", "--get-regexp", r"^url\..*\.pushinsteadof$"])
                .output()?;
            ensure!(
                matches!(rules.status.code(), Some(0 | 1))
                    && !rules.stdout.split(|&b| b == 0).any(|rule| {
                        rule.splitn(2, |&b| b == b'\n')
                            .nth(1)
                            .is_some_and(|prefix| url.as_bytes().starts_with(prefix))
                    }),
                "Git redirects this push URL"
            );
        }
        let effective = git(cwd).args(["ls-remote", "--get-url", &url]).output()?;
        ensure!(
            effective.status.success() && effective.stdout == format!("{url}\n").as_bytes(),
            "Git redirects this repository URL"
        );
        let mut command = git(cwd);
        self.profile(&mut command)?;
        command
            .args(["-c", "credential.helper=", "-c"])
            .arg(format!(
                "credential.https://{}.helper=!{} auth git-credential",
                remote.host,
                self.cli_name()
            ))
            .args([
                "-c",
                "http.followRedirects=false",
                "-c",
                "credential.interactive=false",
            ]);
        Ok(command)
    }

    fn record(self, remote: &Remote, message: &str) {
        if let Ok(dir) = self.directory()
            && let Ok(file) = tempfile::NamedTempFile::new_in(&dir)
        {
            use std::io::Write;
            if writeln!(file.as_file(), "{}  {message}", remote.name).is_ok() {
                let _ = file.persist(dir.join("last-sync"));
            }
        }
    }
}

impl Destination {
    fn new(parent: PathBuf, repository: String, account: Account, error: Option<String>) -> Self {
        let mut folders = Vec::new();
        if let Ok(entries) = fs::read_dir(&parent) {
            for entry in entries.take(4096).flatten() {
                if !entry.file_name().as_encoded_bytes().starts_with(b".")
                    && entry.file_type().is_ok_and(|ty| ty.is_dir())
                {
                    folders.push(entry.path());
                }
            }
            folders.sort();
        }
        if let Some(up) = parent.parent() {
            folders.insert(0, up.to_owned());
        }
        Self {
            parent,
            repository,
            account,
            folders,
            error,
        }
    }
}

impl Client<'_> {
    pub(super) fn open(
        &self,
        provider: Provider,
        operation: Operation,
        root: PathBuf,
        name: String,
        account: Account,
    ) -> Result<Update> {
        ensure!(valid_repository(provider, &name), "Invalid repository name");
        ensure!(
            provider.account()?.as_ref() == Some(&account),
            "Account changed. Reopen the picker"
        );
        let remote = Remote {
            host: account.host.clone(),
            name: name.to_ascii_lowercase(),
        };
        let locations = provider.directory()?.join("checkouts");
        let record = locations.join(worktree::digest(remote.url().as_bytes()));
        let mut error = None;
        match operation {
            Operation::Locate => {
                let home = std::env::var_os("HOME").map(PathBuf::from);
                let mut found = None;
                let start = Instant::now();
                let mut reported = 0;
                let mut scanning = || {
                    let elapsed = start.elapsed().as_secs();
                    if elapsed > reported {
                        self.send(Update::Progress("Looking for a local checkout", elapsed));
                        reported = elapsed;
                    }
                    !self.cancelled()
                };
                let paths = worktree::projects_while(&root, home.as_deref(), &mut scanning);
                for path in paths {
                    ensure!(scanning(), "Cancelled");
                    if Remote::read(&path, false).as_ref() == Some(&remote) {
                        ensure!(found.is_none(), "Multiple clones. Select one in Local");
                        found = Some(path);
                    }
                }
                ensure!(!self.cancelled(), "Cancelled");
                // A one-off location should not expand local project discovery. Recheck
                // its origin every time, since that directory may have been repurposed.
                if found.is_none()
                    && let Ok(data) = fs::read(&record)
                    && let Ok(path) = serde_json::from_slice::<PathBuf>(&data)
                    && path.is_absolute()
                    && path.join(".git").exists()
                    && Remote::read(&path, false).as_ref() == Some(&remote)
                {
                    found = Some(path);
                }
                if let Some(path) = found {
                    let result = self.catch_up(provider, &path, &remote);
                    ensure!(!self.cancelled(), "Cancelled");
                    provider.record(
                        &remote,
                        result.unwrap_or("Fetch failed. Kept the local checkout"),
                    );
                    return Ok(Update::Opened(path));
                }
            }
            Operation::Browse => (),
            Operation::Clone { make_default } => {
                match self.clone_into(provider, &root, &name, &remote) {
                    Ok(path) => {
                        if fs::create_dir_all(&locations).is_ok()
                            && let Ok(file) = tempfile::NamedTempFile::new_in(&locations)
                            && serde_json::to_writer(file.as_file(), &path).is_ok()
                        {
                            let _ = file.persist(record);
                        }
                        if make_default {
                            Settings::edit(&Settings::path()?, |settings, _| {
                                settings.projects_dir = path.parent().map(Path::to_owned);
                            })
                            .context("Cloned, but could not save the default folder")?;
                        }
                        return Ok(Update::Opened(path));
                    }
                    Err(e) => error = Some(e.to_string()),
                }
            }
        }
        Ok(Update::Destination(Box::new(Destination::new(
            root, name, account, error,
        ))))
    }

    fn clone_into(
        &self,
        provider: Provider,
        root: &Path,
        name: &str,
        remote: &Remote,
    ) -> Result<PathBuf> {
        ensure!(!self.cancelled(), "Cancelled");
        fs::create_dir_all(root).context("Cannot create the projects directory")?;
        let root = root.canonicalize()?;
        let leaf = name.rsplit('/').next().unwrap();
        let mut path = root.join(leaf);
        for candidate in [&path, &root.join(name.replace('/', "--"))] {
            if candidate.join(".git").exists()
                && !candidate.is_symlink()
                && Remote::read(candidate, false).as_ref() == Some(remote)
            {
                return Ok(candidate.to_owned());
            }
        }
        if path.symlink_metadata().is_ok() {
            path = root.join(name.replace('/', "--"));
        }
        ensure!(
            path.symlink_metadata().is_err(),
            "Destination already exists. Choose it in Local"
        );
        // Stage outside the visible picker list. A cancellation or failed clone never
        // leaves an incomplete project or replaces a directory another window created.
        let staging = tempfile::Builder::new()
            .prefix(".crit-clone-")
            .tempdir_in(&root)?;
        let mut command = provider.transport(&root, remote, false)?;
        command
            .args(["clone", "--quiet", "--", &remote.url()])
            .arg(staging.path());
        self.run(&mut command, "Cloning repository", 900, false)?;
        ensure!(!self.cancelled(), "Cancelled");
        renameat_with(CWD, staging.path(), CWD, &path, RenameFlags::NOREPLACE)
            .context("The clone destination is unavailable")?;
        Ok(path)
    }

    fn catch_up(&self, provider: Provider, path: &Path, remote: &Remote) -> Result<&'static str> {
        let Some(branch) = tracked(path) else {
            return Ok("Kept local branch without a matching upstream");
        };
        if !clean(path) {
            return Ok("Kept local changes");
        }
        let target = format!("refs/remotes/origin/{branch}");
        let mut command = provider.transport(path, remote, false)?;
        command.args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--",
            &remote.url(),
            &format!("refs/heads/{branch}:{target}"),
        ]);
        self.run(&mut command, "Fetching updates", 60, false)?;
        if self.cancelled()
            || tracked(path).as_ref() != Some(&branch)
            || !clean(path)
            || Remote::read(path, false).as_ref() != Some(remote)
        {
            return Ok("Checkout changed during fetch. Kept local changes");
        }
        if !git(path)
            .args(["merge-base", "--is-ancestor", "HEAD", &target])
            .output()?
            .status
            .success()
        {
            return Ok("Kept local commits");
        }
        ensure!(!self.cancelled(), "Cancelled");
        let output = git(path)
            .args([
                "merge",
                "--ff-only",
                "--no-overwrite-ignore",
                "--quiet",
                &target,
            ])
            .output()?;
        ensure!(output.status.success(), "Could not fast-forward");
        Ok("Checkout up to date")
    }
}

/// The direct handoff has already succeeded. The helper can outlive the short-lived
/// link sender, so unavailable hosting never delays a chat or its ownership receipt.
pub(crate) fn after_handoff(path: &Path, head: &str, branch: &str, work: bool) -> Result<()> {
    let Some(remote) = Remote::read(path, false) else {
        return Ok(());
    };
    let Some(provider) = remote.provider(work) else {
        return Ok(());
    };
    let Some(account) = provider.account()? else {
        return Ok(());
    };
    if !eligible(provider, &account, &remote) || tracked(path).as_deref() != Some(branch) {
        return Ok(());
    }
    Command::new(crate::platform::running_executable()?)
        .arg("__publish-handoff")
        .arg(path)
        .args([head, branch, &remote.url(), &account.user])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
}

fn eligible(provider: Provider, account: &Account, remote: &Remote) -> bool {
    account.host == remote.host
        && (provider == Provider::GitLab
            || remote
                .name
                .split_once('/')
                .is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(&account.user)))
}

pub(crate) fn publish(args: &[OsString]) -> Result<()> {
    let [path, head, branch, url, user] = args else {
        bail!("Incomplete handoff")
    };
    let path = Path::new(path);
    let head = head.to_str().context("Invalid commit")?;
    let branch = branch.to_str().context("Invalid branch")?;
    let remote = url
        .to_str()
        .and_then(Remote::parse)
        .context("Invalid remote")?;
    let provider = remote.provider(false).unwrap();
    let account = provider.account()?.context("Signed out")?;
    ensure!(
        user == &*account.user && eligible(provider, &account, &remote),
        "Account changed"
    );
    let result = push(provider, path, &remote, head, branch);
    provider.record(
        &remote,
        result
            .as_ref()
            .copied()
            .unwrap_or("Push failed. Direct transfer succeeded"),
    );
    result.map(|_| ())
}

fn push(
    provider: Provider,
    path: &Path,
    remote: &Remote,
    head: &str,
    branch: &str,
) -> Result<&'static str> {
    ensure!(
        matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid commit"
    );
    ensure!(
        Remote::read(path, false).as_ref() == Some(remote)
            && Remote::read(path, true).as_ref() == Some(remote)
            && tracked(path).as_deref() == Some(branch),
        "Origin or branch changed"
    );
    // Only the exact committed parent of the snapshot can be published.
    let tracking = format!("refs/remotes/origin/{branch}");
    let destination = git(path)
        .args(["rev-parse", "--symbolic-full-name", "@{push}"])
        .output()?;
    ensure!(
        destination.status.success() && destination.stdout == format!("{tracking}\n").as_bytes(),
        "This branch has a different push destination"
    );
    let previous = git(path)
        .args(["rev-parse", "--verify", &tracking])
        .output()?;
    ensure!(previous.status.success(), "Missing upstream");
    let previous = std::str::from_utf8(&previous.stdout)?.trim_end();
    let current = git(path).args(["rev-parse", "--verify", "HEAD"]).output()?;
    ensure!(
        current.status.success() && current.stdout == format!("{head}\n").as_bytes(),
        "HEAD moved"
    );
    let target = format!("refs/heads/{branch}");
    let mut check = provider.transport(path, remote, false)?;
    check.args(["ls-remote", "--exit-code", "--refs", &remote.url(), &target]);
    let refs = Client(None).run(&mut check, "Checking the upstream", 20, false)?;
    let old = refs
        .trim_end()
        .strip_suffix(&format!("\t{target}"))
        .context("Missing upstream")?;
    if old != head {
        let mut command = provider.transport(path, remote, true)?;
        command.args([
            "push",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--",
            &remote.url(),
            &format!("{head}:{target}"),
        ]);
        Client(None).run(&mut command, "Push", 90, false)?;
    }
    // Pushing by URL bypasses Git's usual update to origin/BRANCH. Never undo a
    // concurrent fetch or roll back a tracking ref with commits of its own.
    if previous != head
        && git(path)
            .args(["merge-base", "--is-ancestor", previous, head])
            .output()?
            .status
            .success()
    {
        let _ = git(path)
            .args(["update-ref", &tracking, head, previous])
            .output();
    }
    Ok(if old == head {
        "Already pushed"
    } else {
        "Pushed committed changes"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_identity_distinguishes_namespaces_hosts_and_publication_permissions() {
        let remote = Remote::parse("git@github.com:Alice/App.git").unwrap();
        assert_eq!(
            remote,
            Remote::parse("https://github.com/alice/app/").unwrap()
        );
        assert_eq!(remote.provider(true), None);
        let mut account = Account {
            host: "github.com".into(),
            user: "alice".into(),
        };
        assert!(eligible(Provider::GitHub, &account, &remote));
        account.user = "someone-else".into();
        assert!(!eligible(Provider::GitHub, &account, &remote));
        let nested = Remote::parse("ssh://git@company.invalid/division/team/app.git").unwrap();
        assert_eq!(nested.name, "division/team/app");
        assert!(!eligible(Provider::GitLab, &account, &nested));
        account.host = "company.invalid".into();
        assert!(eligible(Provider::GitLab, &account, &nested));
        for url in [
            "https://github.com.evil.invalid/alice/app",
            "git@github.com:fork/app.git",
            "https://token@github.com/alice/app",
            "file:///tmp/app",
            "https://github.com/alice/app.git\nhttps://github.com/alice/app",
        ] {
            assert_ne!(Remote::parse(url).as_ref(), Some(&remote));
        }
    }
}
