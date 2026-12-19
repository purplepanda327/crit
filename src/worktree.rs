use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Repository {
    pub root: PathBuf,
    pub common_dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub id: String,
    pub path: PathBuf,
    pub branch: String,
    pub head: String,
    pub is_main: bool,
    pub locked: bool,
    pub bare: bool,
    pub prunable: bool,
}

impl Worktree {
    pub fn label(&self) -> &str {
        if !self.branch.is_empty() {
            &self.branch
        } else if !self.head.is_empty() {
            "detached HEAD"
        } else {
            "terminal"
        }
    }

    /// A missing registration may only be cleaned while it is still missing. A live
    /// checkout that disappears after review can safely release just its registration.
    pub fn matches_removal(&self, reviewed: &Self) -> bool {
        self.id == reviewed.id
            && self.path == reviewed.path
            && self.branch == reviewed.branch
            && (!self.branch.is_empty() || self.head == reviewed.head)
            && (!reviewed.prunable || self.prunable)
    }

    /// Bare repositories have no files and prunable entries (checkout deleted
    /// outside Git) have no directory, so neither can be opened.
    pub fn is_checkout(&self) -> bool {
        !self.bare && !self.prunable
    }
}

pub(crate) fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd);
    // A parent process's Git routing must not redirect operations to another tree.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ] {
        command.env_remove(key);
    }
    command
}

pub(crate) fn checked(command: &mut Command, operation: &str) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("could not run {operation}"))?;
    ensure!(
        output.status.success(),
        "{operation}: {}",
        String::from_utf8_lossy(&output.stderr).trim_end()
    );
    Ok(output)
}

fn output_path(bytes: &[u8]) -> PathBuf {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    PathBuf::from(OsStr::from_bytes(bytes))
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    let mut result = String::with_capacity(24);
    use std::fmt::Write;
    for byte in &hash[..12] {
        write!(result, "{byte:02x}").expect("writing to a string cannot fail");
    }
    result
}

// Git may retain registrations for deleted worktrees. Resolve the existing parent
// in that case as well, so recreating the checkout does not change its identity.
pub(crate) fn canonical_path(path: &Path) -> Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = path.parent().context("worktree path has no parent")?;
            let name = path.file_name().context("worktree path has no file name")?;
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            Ok(canonical_path(parent)?.join(name))
        }
        Err(error) => Err(error).with_context(|| format!("resolve {}", path.display())),
    }
}

pub fn discover(path: &Path) -> Result<Repository> {
    discover_optional(path)?
        .with_context(|| format!("{} is not inside a Git repository", path.display()))
}

/// `Ok(None)` when `path` is outside every Git repository; any other Git
/// failure (unreadable, dubious ownership, bare repository) is an error.
pub fn discover_optional(path: &Path) -> Result<Option<Repository>> {
    let Some(root) = checkout_root(path)? else {
        return Ok(None);
    };
    let common = checked(
        git(&root).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]),
        "discover Git common directory",
    )?;
    let common_dir =
        fs::canonicalize(output_path(&common.stdout)).context("resolve Git common directory")?;
    Ok(Some(Repository { root, common_dir }))
}

fn checkout_root(path: &Path) -> Result<Option<PathBuf>> {
    let cwd = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    // The "not a git repository" match below needs Git's untranslated message.
    let output = git(cwd)
        .env("LC_ALL", "C")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("could not run discover Git worktree")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim_end();
        ensure!(
            stderr.starts_with("fatal: not a git repository"),
            "discover Git worktree: {stderr}"
        );
        return Ok(None);
    }
    let root = fs::canonicalize(output_path(&output.stdout)).context("resolve repository root")?;
    Ok(Some(root))
}

// A one-shot, bounded search keeps the launcher responsive without indexing
// dependency trees or following directory symlinks outside this profile's projects folder.
pub fn projects(root: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    projects_while(root, home, || true)
}

pub(crate) fn projects_while(
    root: &Path,
    home: Option<&Path>,
    keep_going: impl FnMut() -> bool,
) -> Vec<PathBuf> {
    scan_projects(root, home, 32_768, keep_going)
}

fn scan_projects(
    root: &Path,
    _home: Option<&Path>,
    mut remaining: usize,
    mut keep_going: impl FnMut() -> bool,
) -> Vec<PathBuf> {
    let Ok(root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    #[cfg(target_os = "macos")]
    let home = _home.and_then(|path| fs::canonicalize(path).ok());
    let mut found = Vec::new();
    let mut pending = VecDeque::from([(root, 0)]);
    let mut queued = 1;
    while let Some((directory, depth)) = pending.pop_front() {
        if !keep_going() {
            return Vec::new();
        }
        // A stale .git marker must not hide every project beneath this folder.
        if directory.join(".git").exists()
            && git(&directory)
                .args(["rev-parse", "--show-toplevel"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        {
            found.push(directory);
            continue;
        }
        // A large sibling may exhaust the entry budget. Still check the Git
        // markers of directories we already found, without scanning their contents.
        if depth == 4 || remaining == 0 || queued >= 2_048 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.take(remaining) {
            remaining -= 1;
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            if name.as_bytes().starts_with(b".")
                || matches!(
                    name.to_str(),
                    Some("node_modules" | "target" | "vendor" | "dist" | "build")
                )
                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                continue;
            }
            let path = entry.path();
            // Don't spend the Mac home search budget on application data and bundles.
            // Explicitly opening a folder inside either still starts a scan there.
            #[cfg(target_os = "macos")]
            if (home.as_ref() == Some(&directory) && name == "Library")
                || (path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
                    && path.join("Contents/Info.plist").is_file())
            {
                continue;
            }
            pending.push_back((path, depth + 1));
            queued += 1;
            if queued == 2_048 {
                break;
            }
        }
    }
    found.sort();
    found
}

pub fn list(repository: &Repository) -> Result<Vec<Worktree>> {
    // The discovered root may be removed or moved later; the common directory
    // outlives every linked checkout and Git lists identically from it.
    let output = git(&repository.common_dir)
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()
        .context("could not run list Git worktrees")?;
    let mut trees = if output.status.code() == Some(129) {
        // Git < 2.36 has no -z; its newline porcelain never quotes paths.
        let output = checked(
            git(&repository.common_dir).args(["worktree", "list", "--porcelain"]),
            "list Git worktrees",
        )?;
        parse_list(&output.stdout, b'\n')?
    } else {
        ensure!(
            output.status.success(),
            "list Git worktrees: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
        parse_list(&output.stdout, 0)?
    };
    // Git reports a submodule's Git directory as its main worktree; the real
    // checkout is the one `core.worktree` names.
    if let Some(main) = trees.first_mut()
        && !main.bare
        && main.path == repository.common_dir
        && let Ok(top) = checked(
            git(&repository.common_dir).args(["--git-dir=.", "rev-parse", "--show-toplevel"]),
            "locate submodule checkout",
        )
        && let Ok(path) = fs::canonicalize(output_path(&top.stdout))
    {
        main.id = digest(path.as_os_str().as_bytes());
        main.path = path;
    }
    Ok(trees)
}

/// A project's main checkout and the commit its history starts from.
pub fn identity(repository: &Repository) -> Result<(PathBuf, String)> {
    identity_if_initialized(repository)?.context("the repository has no commits")
}

/// An empty repository has no project identity yet. A shallow or unreadable
/// history may still belong to an existing project, so it remains an error.
pub(crate) fn identity_if_initialized(
    repository: &Repository,
) -> Result<Option<(PathBuf, String)>> {
    let main = list(repository)?
        .into_iter()
        .find(|tree| tree.is_main && tree.is_checkout())
        .context("the repository has no main checkout")?;
    let shallow = checked(
        git(&main.path).args(["rev-parse", "--is-shallow-repository"]),
        "inspect Git history",
    )?;
    ensure!(
        shallow.stdout != b"true\n",
        "a shallow clone does not hold its first commit; run git fetch --unshallow"
    );
    if !main.branch.is_empty() && !main.head.is_empty() && main.head.bytes().all(|b| b == b'0') {
        // On an orphan branch the other refs may still hold a protected history.
        let refs = git(&main.path)
            .args(["show-ref", "--head"])
            .output()
            .context("inspect Git references")?;
        if refs.status.code() == Some(1) && refs.stderr.is_empty() {
            return Ok(None);
        }
    }
    let roots = checked(
        git(&main.path).args(["rev-list", "--max-parents=0", "HEAD"]),
        "find the first commit",
    )?;
    // Merged unrelated histories start from several commits; every clone picks the same one.
    let first = roots
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .min()
        .context("the repository has no commits")?;
    Ok(Some((main.path, String::from_utf8(first.to_vec())?)))
}

/// How long a listing is trusted while its fingerprint holds, for what `stat` cannot see: two
/// updates within one timestamp tick that reuse an inode, a symlink retargeted above a
/// checkout, configuration included from outside the repository.
const LISTING_REFRESH: Duration = Duration::from_secs(30);

/// Maximum linked registrations inspected in one poll.
const FINGERPRINT_ENTRIES: usize = 4096;

/// One path in a fingerprint. A directory records its identity only: its mtime moves with
/// every file created inside it (an index rewritten by `git status`, an editor's temporary
/// file), none of which changes the listing.
#[derive(Hash, PartialEq, Eq, Debug)]
enum Stamp {
    Missing(std::io::ErrorKind),
    Directory(u64),
    /// Git replaces refs and `HEAD` by renaming a lock file over them, so the inode marks an
    /// update even when the mtime cannot.
    File {
        inode: u64,
        size: u64,
        modified: (i64, i64),
    },
}

impl Stamp {
    fn of(metadata: std::io::Result<fs::Metadata>) -> Self {
        match metadata {
            Ok(metadata) if metadata.is_dir() => Self::Directory(metadata.ino()),
            Ok(metadata) => Self::File {
                inode: metadata.ino(),
                size: metadata.size(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
            },
            Err(error) => Self::Missing(error.kind()),
        }
    }
}

fn hash_one(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// `directory/name` in a reused buffer: a poll stats a fixed set of names per repository.
fn join_into<'a>(buffer: &'a mut PathBuf, directory: &Path, name: &str) -> &'a Path {
    buffer.as_mut_os_string().clear();
    buffer.push(directory);
    buffer.push(name);
    buffer
}

/// The common files and worktree registrations Git reads to list checkouts. During a full
/// refresh, also discover the loose symbolic ref chain for each HEAD while recording its stamps.
fn metadata_fingerprint(
    common_dir: &Path,
    mut refs: Option<&mut Vec<(PathBuf, Stamp)>>,
) -> Option<u64> {
    let common = admin_fingerprint(
        common_dir,
        common_dir,
        &[
            "packed-refs",
            "config",
            "config.worktree",
            "reftable/tables.list",
        ],
        refs.as_deref_mut(),
    )?;
    Some(hash_one((common, linked_fingerprint(common_dir, refs)?)))
}

fn admin_fingerprint(
    common_dir: &Path,
    admin: &Path,
    files: &[&str],
    refs: Option<&mut Vec<(PathBuf, Stamp)>>,
) -> Option<u64> {
    let mut path = admin.join("HEAD");
    let mut hasher = DefaultHasher::new();
    Stamp::of(fs::symlink_metadata(&path)).hash(&mut hasher);
    if let Some(refs) = refs {
        watch_head_refs(common_dir, admin, &mut path, refs)?;
    }
    for name in files {
        Stamp::of(fs::metadata(join_into(&mut path, admin, name))).hash(&mut hasher);
    }
    Some(hasher.finish())
}

/// Files that can change the ancestry inspected for a main checkout's project key.
pub(crate) fn history_fingerprint(common_dir: &Path) -> Option<u64> {
    let mut refs = Vec::new();
    let admin = admin_fingerprint(
        common_dir,
        common_dir,
        &[
            "packed-refs",
            "reftable/tables.list",
            "shallow",
            "info/grafts",
        ],
        Some(&mut refs),
    )?;
    Some(hash_one((admin, refs)))
}

/// Discover dependencies before asking Git to list. Stamp each ref before reading it so a
/// concurrent update invalidates this snapshot on the next poll. A missing loose target
/// remains watched: Git may create it over a packed ref or an unborn branch.
fn watch_head_refs(
    common_dir: &Path,
    admin: &Path,
    path: &mut PathBuf,
    refs: &mut Vec<(PathBuf, Stamp)>,
) -> Option<()> {
    let mut contents = Vec::new();
    // Git's symbolic-ref chains are bounded. Leave malformed or oversized refs to Git.
    for depth in 0..16 {
        let metadata = match fs::symlink_metadata(&*path) {
            Ok(metadata) if metadata.is_file() => metadata,
            // Git also handles legacy ref symlinks, whose meaning can differ from the OS's.
            // Delegate those repositories to Git on every poll.
            Ok(_) => return None,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                if depth > 0 {
                    refs.push((path.clone(), Stamp::Missing(error.kind())));
                }
                return Some(());
            }
            Err(_) => return None,
        };
        if depth > 0 {
            refs.push((path.clone(), Stamp::of(Ok(metadata))));
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&*path)
            .ok()?;
        contents.clear();
        file.take(4097).read_to_end(&mut contents).ok()?;
        if contents.len() > 4096 {
            return None;
        }
        let Some(target) = contents.strip_prefix(b"ref:") else {
            return Some(());
        };
        let target = target.trim_ascii();
        let name = Path::new(OsStr::from_bytes(target));
        if !name.starts_with("refs")
            || !name
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return None;
        }
        // These namespaces are private to the worktree, including in the files ref backend.
        let private = ["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
            .iter()
            .any(|prefix| target.starts_with(prefix.as_bytes()));
        path.clear();
        path.push(if private { admin } else { common_dir });
        path.push(name);
    }
    None
}

/// Each linked worktree's registration, combined regardless of order. Git removes the
/// directory along with the last one.
fn linked_fingerprint(
    common_dir: &Path,
    mut refs: Option<&mut Vec<(PathBuf, Stamp)>>,
) -> Option<u64> {
    let entries = match fs::read_dir(common_dir.join("worktrees")) {
        Ok(entries) => entries,
        Err(error) => return Some(hash_one(Stamp::Missing(error.kind()))),
    };
    let mut sum = 0u64;
    for (index, entry) in entries.enumerate() {
        if index == FINGERPRINT_ENTRIES {
            return None;
        }
        let registration = entry.ok()?.path();
        let stamp = admin_fingerprint(
            common_dir,
            &registration,
            &["gitdir", "locked", "reftable/tables.list"],
            refs.as_deref_mut(),
        )?;
        sum = sum.wrapping_add(hash_one((&registration, stamp)));
    }
    Some(sum)
}

/// Each listed checkout and its `.git`: a checkout deleted outside Git turns prunable without
/// touching the common directory.
fn checkouts_fingerprint(paths: &[PathBuf]) -> u64 {
    let mut hasher = DefaultHasher::new();
    let mut git = PathBuf::new();
    for path in paths {
        path.hash(&mut hasher);
        Stamp::of(fs::symlink_metadata(path)).hash(&mut hasher);
        Stamp::of(fs::metadata(join_into(&mut git, path, ".git"))).hash(&mut hasher);
    }
    hasher.finish()
}

/// A repository's last listing, as `ListingCache` remembers it.
struct Listed {
    common_dir: PathBuf,
    /// Taken before the listing ran; `None` when Git must resolve the repository on each poll.
    metadata: Option<u64>,
    refs: Vec<(PathBuf, Stamp)>,
    checkouts: u64,
    /// The listed checkouts, which the next `checkouts_fingerprint` stamps.
    paths: Vec<PathBuf>,
    at: Instant,
}

/// Lists a polled repository again only when something `list` reads may have changed, so an
/// idle repository costs a `stat` per checked-out ref, worktree file and checkout per poll instead
/// of a Git process.
#[derive(Default)]
pub struct ListingCache {
    listed: Vec<Listed>,
}

impl ListingCache {
    /// `Ok(None)` while nothing the repository's last listing depends on has changed and that
    /// listing is younger than `LISTING_REFRESH`; otherwise lists afresh. A failed listing
    /// changes nothing here, so the next call tries again.
    pub fn refresh(&mut self, repository: &Repository) -> Result<Option<Vec<Worktree>>> {
        self.refresh_at(repository, Instant::now())
    }

    fn refresh_at(
        &mut self,
        repository: &Repository,
        now: Instant,
    ) -> Result<Option<Vec<Worktree>>> {
        let index = self
            .listed
            .iter()
            .position(|listed| listed.common_dir == repository.common_dir);
        let mut checkouts =
            checkouts_fingerprint(index.map_or(&[], |index| self.listed[index].paths.as_slice()));
        if let Some(listed) = index.map(|index| &self.listed[index])
            && now.saturating_duration_since(listed.at) < LISTING_REFRESH
            && listed.metadata.is_some()
            && listed.checkouts == checkouts
            && listed.metadata == metadata_fingerprint(&repository.common_dir, None)
            && listed
                .refs
                .iter()
                .all(|(path, stamp)| Stamp::of(fs::symlink_metadata(path)) == *stamp)
        {
            return Ok(None);
        }
        let mut refs = Vec::new();
        let metadata = metadata_fingerprint(&repository.common_dir, Some(&mut refs));
        let trees = list(repository)?;
        let index = index.unwrap_or_else(|| {
            self.listed.push(Listed {
                common_dir: repository.common_dir.clone(),
                metadata: None,
                refs: Vec::new(),
                checkouts: 0,
                paths: Vec::new(),
                at: now,
            });
            self.listed.len() - 1
        });
        let listed = &mut self.listed[index];
        if !trees.iter().map(|tree| &tree.path).eq(&listed.paths) {
            // Checkouts new to this listing are stamped after it: one deleted in between
            // shows at the next `LISTING_REFRESH`.
            listed.paths.clear();
            listed
                .paths
                .extend(trees.iter().map(|tree| tree.path.clone()));
            checkouts = checkouts_fingerprint(&listed.paths);
        }
        listed.metadata = metadata;
        listed.refs = refs;
        listed.checkouts = checkouts;
        listed.at = now;
        Ok(Some(trees))
    }
}

pub(crate) fn branch_exists(repository: &Repository, branch: &str) -> Result<bool> {
    let exists = git(&repository.root)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .context("check whether branch exists")?;
    ensure!(
        exists.status.success() || exists.status.code() == Some(1),
        "could not inspect branch {branch:?}: {}",
        String::from_utf8_lossy(&exists.stderr).trim_end()
    );
    Ok(exists.status.success())
}

fn parse_list(bytes: &[u8], separator: u8) -> Result<Vec<Worktree>> {
    let mut trees = Vec::new();
    let mut current: Option<Worktree> = None;
    for field in bytes.split(|byte| *byte == separator) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            if let Some(tree) = current.take() {
                trees.push(tree);
            }
            // An unresolvable registered path (dead mount, no permission) must not
            // break the whole listing; Git prints absolute paths.
            let raw = Path::new(OsStr::from_bytes(path));
            let path = canonical_path(raw).unwrap_or_else(|_| raw.to_path_buf());
            current = Some(Worktree {
                id: digest(path.as_os_str().as_bytes()),
                path,
                branch: String::new(),
                head: String::new(),
                is_main: trees.is_empty(),
                locked: false,
                bare: false,
                prunable: false,
            });
        } else if let Some(tree) = current.as_mut() {
            if let Some(head) = field.strip_prefix(b"HEAD ") {
                tree.head = String::from_utf8(head.to_vec()).context("non-UTF-8 Git object id")?;
            } else if let Some(branch) = field.strip_prefix(b"branch refs/heads/") {
                // Display and comparison only: checkouts are reopened by path.
                tree.branch = String::from_utf8_lossy(branch).into_owned();
            } else if field == b"locked" || field.starts_with(b"locked ") {
                tree.locked = true;
            } else if field == b"bare" {
                tree.bare = true;
            } else if field == b"prunable" || field.starts_with(b"prunable ") {
                tree.prunable = true;
            }
        }
    }
    if let Some(tree) = current {
        trees.push(tree);
    }
    Ok(trees)
}

/// Only ignored, untracked files are eligible for local configuration copying.
/// Checking the index separately prevents copying a tracked file deleted locally.
pub(crate) fn ignored_local_file(root: &Path, relative: &Path) -> Result<bool> {
    let tracked = checked(
        git(root)
            .args(["--literal-pathspecs", "ls-files", "-z", "--"])
            .arg(relative),
        "inspect local configuration tracking",
    )?;
    if !tracked.stdout.is_empty() {
        return Ok(false);
    }
    let ignored = git(root)
        // The exact index entry was checked above. A wildcard in the filename
        // must not match a different tracked entry, and a leading ':' is literal.
        .args(["check-ignore", "--no-index", "--quiet", "--"])
        .arg(Path::new(".").join(relative))
        .output()
        .context("inspect local configuration ignore rule")?;
    ensure!(
        ignored.status.success() || ignored.status.code() == Some(1),
        "could not inspect local configuration ignore rule: {}",
        String::from_utf8_lossy(&ignored.stderr).trim_end()
    );
    Ok(ignored.status.success())
}

fn branch_slug(branch: &str) -> String {
    let mut slug = String::new();
    for byte in branch.bytes() {
        if slug.len() >= 48 {
            break;
        }
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            slug.push(char::from(byte));
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "branch".to_owned()
    } else {
        slug.to_owned()
    }
}

pub fn create(repository: &Repository, branch: &str, base: Option<&str>) -> Result<Worktree> {
    ensure!(
        !branch.is_empty() && !branch.starts_with('-'),
        "invalid branch name: {branch:?}"
    );
    checked(
        git(&repository.root).args(["check-ref-format", &format!("refs/heads/{branch}")]),
        "validate branch name",
    )?;
    if let Some(base) = base {
        ensure!(
            !base.is_empty() && !base.starts_with('-'),
            "invalid base revision: {base:?}"
        );
    }
    let exists = branch_exists(repository, branch)?;
    let base_commit = if exists && base.is_none() {
        None
    } else {
        let revision = format!("{}^{{commit}}", base.unwrap_or("HEAD"));
        let output = checked(
            git(&repository.root).args(["rev-parse", "--verify", "--end-of-options", &revision]),
            "resolve worktree base commit",
        )?;
        if exists {
            // A base applies to new branches only; never silently open the
            // existing branch at another commit.
            let existing = checked(
                git(&repository.root).args([
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("refs/heads/{branch}^{{commit}}"),
                ]),
                "resolve existing branch commit",
            )?;
            if existing.stdout != output.stdout {
                let id = String::from_utf8_lossy(&existing.stdout);
                let id = id.trim_end();
                bail!(
                    "branch {branch} already exists at {}; it was not created from {}. Omit the base to open the existing branch, or choose a new name",
                    id.get(..12).unwrap_or(id),
                    base.unwrap_or("HEAD")
                );
            }
            None
        } else {
            Some(
                String::from_utf8(output.stdout)
                    .context("non-UTF-8 Git commit id")?
                    .trim_end()
                    .to_owned(),
            )
        }
    };
    let trees = list(repository)?;
    add_checkout(repository, branch, base_commit.as_deref(), &trees)
}

fn add_checkout(
    repository: &Repository,
    branch: &str,
    base_commit: Option<&str>,
    trees: &[Worktree],
) -> Result<Worktree> {
    let main = trees
        .iter()
        .find(|tree| tree.is_main)
        .context("repository has no main worktree")?;
    let parent = main
        .path
        .parent()
        .context("repository root has no parent directory")?;
    let directory = parent
        .join(".crit-worktrees")
        .join(digest(repository.common_dir.as_os_str().as_bytes()));
    let target = directory.join(format!(
        "{}-{}",
        branch_slug(branch),
        digest(branch.as_bytes())
    ));
    ensure!(
        !target.try_exists()?,
        "worktree destination already exists: {}",
        target.display()
    );
    fs::create_dir_all(&directory).with_context(|| format!("create {}", directory.display()))?;
    let mut command = git(&repository.root);
    command.args(["worktree", "add"]);
    if let Some(commit) = base_commit {
        command
            .arg("-b")
            .arg(branch)
            .arg("--")
            .arg(&target)
            .arg(commit);
    } else {
        command.arg("--").arg(&target).arg(branch);
    }
    checked(&mut command, "create Git worktree")?;
    let target = fs::canonicalize(&target).context("resolve new worktree")?;
    list(repository)?
        .into_iter()
        .find(|tree| tree.path == target)
        .context("Git created the checkout but did not report it in the worktree list")
}

/// What deleting a checkout loses for good. Every removal also deletes the ignored files,
/// which are not counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loss {
    /// Paths with uncommitted changes, untracked files among them.
    pub files: usize,
    /// Commits that only the checkout's detached HEAD holds: no branch, tag or other ref.
    pub commits: usize,
}

impl Loss {
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }
}

/// Whether a ref keeps `head` once the checkout that has it detached is gone.
fn retained(repository: &Repository, head: &str) -> Result<bool> {
    let refs = checked(
        git(&repository.common_dir).args([
            "for-each-ref",
            "--contains",
            head,
            "--count=1",
            "--format=%(refname)",
        ]),
        "check whether the detached commit is retained by a Git ref",
    )?;
    Ok(!refs.stdout.is_empty())
}

fn status(checkout: &Path) -> Result<Vec<u8>> {
    let status = checked(
        git(checkout).args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ]),
        "check worktree for local changes",
    )?;
    Ok(status.stdout)
}

/// Entries of `status`. A rename or a copy names its source in a field of its own.
fn changed_paths(status: &[u8]) -> usize {
    let mut fields = status.split(|byte| *byte == 0).filter(|f| !f.is_empty());
    let mut count = 0;
    while let Some(entry) = fields.next() {
        count += 1;
        if entry.iter().take(2).any(|code| matches!(code, b'R' | b'C')) {
            fields.next();
        }
    }
    count
}

/// What `remove` refuses to delete and `discard` deletes. A checkout that is missing on disk
/// has no files left to lose.
pub fn loss(repository: &Repository, worktree: &Worktree) -> Result<Loss> {
    let mut loss = Loss::default();
    if worktree.branch.is_empty()
        && !worktree.head.is_empty()
        && !retained(repository, &worktree.head)?
    {
        // `--all` would count the checkout's own HEAD as a ref that keeps them.
        let count = checked(
            git(&repository.common_dir).args([
                "rev-list",
                "--count",
                &worktree.head,
                "--not",
                "--glob=refs/*",
            ]),
            "count the commits that only the detached checkout holds",
        )?;
        let count = String::from_utf8_lossy(&count.stdout).trim().parse();
        loss.commits = count.unwrap_or(1).max(1);
    }
    match fs::symlink_metadata(&worktree.path) {
        // A folder that is no checkout any more has no changes of this worktree's to report.
        Ok(_) if worktree.prunable => {}
        Ok(_) => loss.files = changed_paths(&status(&worktree.path)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", worktree.path.display()));
        }
    }
    Ok(loss)
}

/// Removes a clean checkout and keeps its branch. It refuses one that holds what `loss`
/// reports.
pub fn remove(repository: &Repository, worktree: &Worktree) -> Result<()> {
    delete(repository, worktree, false)
}

/// Removes a checkout together with what `loss` reports. Its branch is kept all the same.
pub fn discard(repository: &Repository, worktree: &Worktree) -> Result<()> {
    delete(repository, worktree, true)
}

/// Forgets each checkout in `trees` whose folder is gone, as `git worktree prune` would, and
/// returns those it forgot. One whose removal would lose something stays for the user to
/// decide: a locked registration, or a detached commit that no branch or tag holds. `spare`
/// exempts a checkout, and `guard` is held around each removal.
pub fn prune<G>(
    repository: &Repository,
    trees: &[Worktree],
    spare: impl Fn(&Worktree) -> bool,
    guard: impl Fn(&Worktree) -> Result<G>,
) -> Vec<Worktree> {
    trees
        .iter()
        .filter(|tree| tree.prunable && !tree.locked && !tree.is_main && !spare(tree))
        .filter(|tree| {
            guard(tree)
                .and_then(|_guard| remove(repository, tree))
                .is_ok()
        })
        .cloned()
        .collect()
}

fn delete(repository: &Repository, worktree: &Worktree, discard: bool) -> Result<()> {
    let path = canonical_path(&worktree.path)?;
    let trees = list(repository)?;
    let current = trees
        .iter()
        .find(|tree| tree.path == path && tree.id == worktree.id)
        .context("worktree is not registered in this repository")?;
    ensure!(!current.is_main, "refusing to remove the main worktree");
    ensure!(!current.locked, "refusing to remove a locked worktree");
    ensure!(
        current.matches_removal(worktree),
        "the checkout changed after it was selected; review it again"
    );
    if !discard && current.branch.is_empty() && !current.head.is_empty() {
        ensure!(
            retained(repository, &current.head)?,
            "this detached commit has no branch or tag; create one before removing the worktree"
        );
    }
    if let Some(nested) = trees.iter().find(|tree| {
        tree.path != current.path && tree.is_checkout() && tree.path.starts_with(&current.path)
    }) {
        bail!(
            "refusing to remove a worktree containing another checkout: {}",
            nested.path.display()
        );
    }
    // A checkout deleted outside Git leaves only its registration: nothing to inspect. One
    // emptied instead leaves a folder that Git will not take for a worktree, so it goes first.
    // Only an empty folder can be removed this way.
    if current.prunable && worktree.prunable {
        let _ = fs::remove_dir(&current.path);
    }
    let missing = matches!(
        fs::symlink_metadata(&current.path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    );
    let mut dirty = false;
    if !missing {
        ensure!(
            !current.prunable,
            "{} is no longer a checkout but holds other files; move or delete it, then remove the worktree",
            current.path.display()
        );
        ensure!(
            !worktree.prunable,
            "the missing checkout has reappeared; review it again"
        );
        let checkout = discover(&current.path)?;
        ensure!(
            checkout.root == current.path && checkout.common_dir == repository.common_dir,
            "the checkout directory now belongs to a different repository"
        );
        dirty = !status(&current.path)?.is_empty();
        if dirty && !discard {
            bail!(
                "refusing to remove dirty worktree {}",
                current.path.display()
            );
        }
        ensure_deletable(&current.path)?;
    }
    // Git performs its own final cleanliness/lock checks. Force only past the changes that
    // were to be discarded, never past a lock, and never delete the branch: a checkout and
    // its branch have independent lifetimes.
    let mut command = git(&repository.common_dir);
    command.args(["worktree", "remove"]);
    if dirty {
        command.arg("--force");
    }
    checked(command.arg("--").arg(&current.path), "remove Git worktree")?;
    Ok(())
}

/// Git deletes ignored files along with the checkout and, when one deletion
/// fails midway, still drops the registration, leaving a half-deleted checkout.
/// Refuse up front when a directory cannot be emptied.
fn ensure_deletable(root: &Path) -> Result<()> {
    let check_access = |directory: &Path, access| -> Result<()> {
        let name = std::ffi::CString::new(directory.as_os_str().as_bytes())
            .with_context(|| format!("inspect {}", directory.display()))?;
        ensure!(
            unsafe { libc::access(name.as_ptr(), access) } == 0,
            "refusing to remove: {} is not writable by you (often created by a container); fix its ownership or delete it, then retry",
            directory.display()
        );
        Ok(())
    };
    // Git must unlink the checkout itself after emptying its contents.
    check_access(
        root.parent().context("checkout has no parent")?,
        libc::W_OK | libc::X_OK,
    )?;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        check_access(&directory, libc::R_OK | libc::W_OK | libc::X_OK)?;
        let entries =
            fs::read_dir(&directory).with_context(|| format!("read {}", directory.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("read {}", directory.display()))?;
            // Symlinks are never followed: Git removes the link itself.
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn repository() -> (TempDir, Repository) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo with spaces");
        fs::create_dir(&root).unwrap();
        checked(
            git(&root).args(["init", "-b", "main"]),
            "init test repository",
        )
        .unwrap();
        checked(
            git(&root).args([
                "-c",
                "user.name=Crit Test",
                "-c",
                "user.email=crit@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ]),
            "commit test repository",
        )
        .unwrap();
        let repository = discover(&root).unwrap();
        (directory, repository)
    }

    #[test]
    fn rediscovery_tracks_external_head_changes_per_worktree() {
        let (_directory, repository) = repository();
        let linked = create(&repository, "linked", None).unwrap();
        let main = list(&repository).unwrap().remove(0);
        checked(
            git(&repository.root).args(["switch", "-c", "switched"]),
            "switch external branch",
        )
        .unwrap();
        let trees = list(&repository).unwrap();
        let refreshed = trees.iter().find(|tree| tree.id == main.id).unwrap();
        assert_eq!(refreshed.label(), "switched");
        assert_eq!(
            trees
                .iter()
                .find(|tree| tree.id == linked.id)
                .unwrap()
                .label(),
            "linked"
        );

        checked(
            git(&repository.root).args(["branch", "-m", "renamed"]),
            "rename external branch",
        )
        .unwrap();
        assert_eq!(list(&repository).unwrap()[0].label(), "renamed");
        checked(
            git(&linked.path).args(["checkout", "--detach", "HEAD"]),
            "detach linked checkout",
        )
        .unwrap();
        let trees = list(&repository).unwrap();
        let detached = trees.iter().find(|tree| tree.id == linked.id).unwrap();
        assert!(detached.branch.is_empty());
        assert_eq!(detached.head, linked.head);
        assert_eq!(detached.label(), "detached HEAD");
        assert_eq!(
            trees
                .iter()
                .find(|tree| tree.id == main.id)
                .unwrap()
                .label(),
            "renamed"
        );
    }

    #[test]
    fn ignored_local_configuration_excludes_tracked_and_unignored_files() {
        let (_directory, repository) = repository();
        fs::write(repository.root.join(".gitignore"), "**/env/*.env*\n").unwrap();
        fs::create_dir(repository.root.join("env")).unwrap();
        let relative = Path::new("env/keycloak.env");
        fs::write(repository.root.join(relative), "fixture").unwrap();
        assert!(ignored_local_file(&repository.root, relative).unwrap());
        assert!(!ignored_local_file(&repository.root, Path::new("env/database.db")).unwrap());
        checked(
            git(&repository.root)
                .args(["add", "--force", "--"])
                .arg(relative),
            "track ignored configuration",
        )
        .unwrap();
        fs::remove_file(repository.root.join(relative)).unwrap();
        assert!(!ignored_local_file(&repository.root, relative).unwrap());

        for name in ["env/[k]eycloak.env", "env/ke*cloak.env"] {
            assert!(ignored_local_file(&repository.root, Path::new(name)).unwrap());
        }
        fs::write(repository.root.join(".gitignore"), "*.env\n").unwrap();
        assert!(ignored_local_file(&repository.root, Path::new(":(glob)key.env")).unwrap());
    }

    #[test]
    fn canonical_missing_relative_checkout_starts_in_current_directory() {
        let path = Path::new("crit-missing-relative-test-checkout");
        assert!(!path.exists());
        assert_eq!(
            canonical_path(path).unwrap(),
            fs::canonicalize(".").unwrap().join(path)
        );
    }

    #[test]
    fn project_search_finds_checkouts_without_duplicate_roots_or_dependency_trees() {
        let (directory, repository) = repository();
        fs::write(directory.path().join(".git"), "stale Git marker").unwrap();
        let linked = directory.path().join("linked checkout");
        checked(
            git(&repository.root)
                .args(["worktree", "add", "-b", "linked"])
                .arg(&linked),
            "create linked checkout",
        )
        .unwrap();
        let dependency = directory.path().join("node_modules/dependency");
        fs::create_dir_all(&dependency).unwrap();
        checked(
            git(&dependency).args(["init", "-b", "main"]),
            "init dependency",
        )
        .unwrap();
        let outside = tempfile::tempdir().unwrap();
        checked(
            git(outside.path()).args(["init", "-b", "main"]),
            "init outside checkout",
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), directory.path().join("shortcut")).unwrap();
        let nested = linked.join("nested");
        fs::create_dir(&nested).unwrap();
        let linked = fs::canonicalize(linked).unwrap();
        assert!(projects(&nested, None).is_empty());
        assert_eq!(
            projects(&repository.root, Some(directory.path())).as_slice(),
            std::slice::from_ref(&repository.root)
        );
        assert_eq!(
            projects(directory.path(), Some(directory.path())),
            vec![linked, repository.root],
        );
    }

    #[test]
    fn project_search_finishes_queued_folders_at_the_scan_limit() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut expected = Vec::new();
        for name in ["a", "b", "c"] {
            let directory = root.join(name);
            fs::create_dir(&directory).unwrap();
            fs::write(directory.join("unrelated"), "").unwrap();
        }
        // Use enumeration order so the first directory would consume the
        // remaining budget before its queued siblings were visited.
        for entry in fs::read_dir(&root).unwrap().skip(1) {
            let folder = entry.unwrap().path();
            checked(git(&folder).args(["init", "-q"]), "init project").unwrap();
            expected.push(folder);
        }
        expected.sort();
        assert_eq!(scan_projects(&root, None, 3, || true), expected);
        assert!(projects_while(&root, None, || false).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn automatic_home_search_skips_library_and_app_bundles_but_allows_explicit_paths() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let library = home.join("Library");
        let contents = home.join("Example.APP/Contents");
        fs::create_dir_all(&contents).unwrap();
        fs::write(contents.join("Info.plist"), "").unwrap();
        let normal = home.join("ordinary.app/project");
        let embedded = contents.join("Resources/repo");
        let app_data = library.join("nested/repo");
        for path in [&normal, &embedded, &app_data] {
            fs::create_dir_all(path).unwrap();
            checked(git(path).arg("init"), "init repo").unwrap();
        }
        assert_eq!(projects(&home, Some(&home)), [normal]);
        assert_eq!(projects(&library, None), [app_data]);
        assert_eq!(projects(&contents, None), [embedded]);
    }

    #[test]
    fn nul_porcelain_preserves_path_whitespace_and_lock_reason() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("space\nand\ttab");
        fs::create_dir(&path).unwrap();
        let mut bytes = b"worktree ".to_vec();
        bytes.extend_from_slice(path.as_os_str().as_bytes());
        bytes.extend_from_slice(
            b"\0HEAD abc\0branch refs/heads/topic\0locked because work matters\0\0",
        );
        let trees = parse_list(&bytes, 0).unwrap();
        assert_eq!(trees.len(), 1);
        assert_eq!(trees[0].path, fs::canonicalize(path).unwrap());
        assert_eq!(trees[0].branch, "topic");
        assert!(trees[0].locked);
    }

    #[test]
    fn removal_refuses_main_dirty_and_locked_and_keeps_branch() {
        let (_directory, repository) = repository();
        assert!(remove(&repository, &list(&repository).unwrap()[0]).is_err());
        let tree = create(&repository, "feature/a", None).unwrap();
        fs::write(tree.path.join("untracked"), "keep me").unwrap();
        assert!(
            remove(&repository, &tree)
                .unwrap_err()
                .to_string()
                .contains("dirty")
        );
        fs::remove_file(tree.path.join("untracked")).unwrap();
        checked(
            git(&repository.root)
                .args(["worktree", "lock", "--"])
                .arg(&tree.path),
            "lock test worktree",
        )
        .unwrap();
        assert!(
            remove(&repository, &tree)
                .unwrap_err()
                .to_string()
                .contains("locked")
        );
        checked(
            git(&repository.root)
                .args(["worktree", "unlock", "--"])
                .arg(&tree.path),
            "unlock test worktree",
        )
        .unwrap();
        remove(&repository, &tree).unwrap();
        assert!(!tree.path.exists());
        checked(
            git(&repository.root).args(["show-ref", "--verify", "refs/heads/feature/a"]),
            "retain removed worktree branch",
        )
        .unwrap();
        let recreated = create(&repository, "feature/a", None).unwrap();
        assert_eq!(recreated.id, tree.id);
        assert_eq!(recreated.head, tree.head);
    }

    #[test]
    fn removal_preserves_a_nested_checkout_even_when_git_ignores_it() {
        let (_directory, repository) = repository();
        let parent = create(&repository, "parent", None).unwrap();
        let nested = parent.path.join("nested");
        run(git(&repository.root)
            .args(["worktree", "add", "-b", "inside", "--"])
            .arg(&nested));
        fs::write(repository.common_dir.join("info/exclude"), "nested/\n").unwrap();
        fs::write(nested.join("unsaved"), "draft").unwrap();
        assert!(
            remove(&repository, &parent)
                .unwrap_err()
                .to_string()
                .contains("another checkout")
        );
        assert!(nested.join("unsaved").exists());
        assert_eq!(list(&repository).unwrap().len(), 3);
    }

    #[test]
    fn colliding_slugs_and_option_like_refs_are_safe() {
        let (_directory, repository) = repository();
        assert!(create(&repository, "--detach", None).is_err());
        assert!(create(&repository, "bad..name", None).is_err());
        assert!(create(&repository, "valid", Some("--help")).is_err());
        let first = create(&repository, "topic/a", None).unwrap();
        let second = create(&repository, "topic-a", None).unwrap();
        assert_ne!(first.path, second.path);
        assert_ne!(first.id, second.id);
    }

    #[test]
    fn list_and_remove_survive_loss_of_the_discovered_root() {
        let (_directory, repository) = repository();
        let first = create(&repository, "first", None).unwrap();
        let second = create(&repository, "second", None).unwrap();
        // Crit may have been opened inside a linked checkout that is removed later.
        let opened = discover(&first.path).unwrap();
        assert_eq!(opened.root, first.path);
        remove(&opened, &first).unwrap();
        assert!(!opened.root.exists());
        let trees = list(&opened).unwrap();
        assert_eq!(trees.len(), 2);
        assert!(trees[0].is_main);
        assert!(trees.iter().any(|tree| tree.id == second.id));
        remove(&opened, &second).unwrap();
        assert_eq!(list(&opened).unwrap().len(), 1);
    }

    #[test]
    fn newline_porcelain_from_git_2_34_parses() {
        // Verbatim output of Git 2.34.1, which has no `-z`: main, a deleted checkout, a locked one.
        let bytes = b"worktree /tmp/tmp.DxGRnf9rz2/repo\nHEAD 892b551236f0a36cd8a198af890d0cd3c388c3a9\nbranch refs/heads/main\n\nworktree /tmp/tmp.DxGRnf9rz2/gone\nHEAD 892b551236f0a36cd8a198af890d0cd3c388c3a9\nbranch refs/heads/gone\nprunable gitdir file points to non-existent location\n\nworktree /tmp/tmp.DxGRnf9rz2/locked\nHEAD 892b551236f0a36cd8a198af890d0cd3c388c3a9\nbranch refs/heads/locked\nlocked on usb\n\n";
        let trees = parse_list(bytes, b'\n').unwrap();
        assert_eq!(trees.len(), 3);
        assert_eq!(
            trees.iter().map(|tree| tree.is_main).collect::<Vec<_>>(),
            [true, false, false]
        );
        assert_eq!(
            trees.iter().map(|tree| tree.prunable).collect::<Vec<_>>(),
            [false, true, false]
        );
        assert_eq!(
            trees.iter().map(|tree| tree.locked).collect::<Vec<_>>(),
            [false, false, true]
        );
        assert_eq!(trees[1].branch, "gone");
        assert!(trees[2].path.ends_with("locked"));
    }

    #[test]
    fn submodule_main_worktree_is_its_checkout() {
        let (directory, library) = repository();
        let superproject = directory.path().join("super");
        fs::create_dir(&superproject).unwrap();
        checked(
            git(&superproject).args(["init", "-b", "main"]),
            "init superproject",
        )
        .unwrap();
        checked(
            git(&superproject)
                .args(["-c", "protocol.file.allow=always", "submodule", "add", "--"])
                .arg(&library.root)
                .arg("libs/lib"),
            "add submodule",
        )
        .unwrap();
        let checkout = fs::canonicalize(superproject.join("libs/lib")).unwrap();
        let submodule = discover(&checkout).unwrap();
        assert_ne!(submodule.common_dir, checkout);
        let trees = list(&submodule).unwrap();
        assert_eq!(trees[0].path, checkout);
        assert!(trees[0].is_main && trees[0].is_checkout());
    }

    #[test]
    fn missing_checkouts_are_hidden_removable_and_recreatable() {
        let (_directory, repository) = repository();
        let tree = create(&repository, "feat", None).unwrap();
        fs::remove_dir_all(&tree.path).unwrap();
        let trees = list(&repository).unwrap();
        let listed = trees.iter().find(|listed| listed.id == tree.id).unwrap();
        assert!(listed.prunable && !listed.is_checkout());
        remove(&repository, &tree).unwrap();
        assert_eq!(list(&repository).unwrap().len(), 1);
        let recreated = create(&repository, "feat", None).unwrap();
        assert_eq!(recreated.id, tree.id);
    }

    #[test]
    fn bare_repository_entry_is_not_offered_as_a_checkout() {
        let (directory, source) = repository();
        checked(
            git(directory.path())
                .args(["clone", "--bare", "--quiet", "--"])
                .arg(&source.root)
                .arg("bare.git"),
            "clone bare repository",
        )
        .unwrap();
        checked(
            git(&directory.path().join("bare.git")).args([
                "worktree",
                "add",
                "--quiet",
                "../wt-main",
                "main",
            ]),
            "add checkout to bare repository",
        )
        .unwrap();
        let repository = discover(&directory.path().join("wt-main")).unwrap();
        let trees = list(&repository).unwrap();
        assert!(trees[0].is_main && trees[0].bare && !trees[0].is_checkout());
        let created = create(&repository, "topic", None).unwrap();
        let expected = fs::canonicalize(directory.path())
            .unwrap()
            .join(".crit-worktrees");
        assert!(created.path.starts_with(expected));
    }

    #[test]
    fn non_utf8_branch_names_do_not_break_listing() {
        let (_directory, repository) = repository();
        // A symbolic HEAD exercises Git's real porcelain without requiring the
        // filesystem to store a non-UTF-8 loose-ref filename (APFS rejects those).
        checked(
            git(&repository.root)
                .args(["symbolic-ref", "HEAD"])
                .arg(OsStr::from_bytes(b"refs/heads/caf\xe9")),
            "select non-UTF-8 branch",
        )
        .unwrap();
        let trees = list(&repository).unwrap();
        assert!(trees[0].label().contains('\u{FFFD}'));
    }

    #[test]
    fn existing_branch_at_another_commit_refuses_an_explicit_base() {
        let (_directory, repository) = repository();
        for name in ["topic", "same"] {
            checked(
                git(&repository.root).args(["branch", name]),
                "create existing test branch",
            )
            .unwrap();
        }
        let old = list(&repository).unwrap().remove(0).head;
        checked(
            git(&repository.root).args([
                "-c",
                "user.name=Crit Test",
                "-c",
                "user.email=crit@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "advance main",
            ]),
            "advance main",
        )
        .unwrap();
        let error = create(&repository, "topic", Some("main"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(list(&repository).unwrap().len(), 1);
        assert_eq!(create(&repository, "topic", None).unwrap().head, old);
        // A base that names the branch's own commit is not a conflict.
        assert_eq!(create(&repository, "same", Some("same")).unwrap().head, old);
    }

    #[test]
    fn ignore_rule_errors_include_git_reason() {
        let (_directory, repository) = repository();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), repository.root.join("env")).unwrap();
        let error = ignored_local_file(&repository.root, Path::new("env/secret.env"))
            .unwrap_err()
            .to_string();
        // Git echoes the pathspec in every locale: only its stderr can put it here.
        assert!(error.contains("env/secret.env"), "{error}");
    }

    #[test]
    fn removal_rechecks_the_reviewed_checkout_and_protects_detached_work() {
        let (_temp, repo) = repository();
        let requested = create(&repo, "first", None).unwrap();
        run(git(&requested.path).args(["switch", "-c", "second"]));
        assert!(
            remove(&repo, &requested)
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
        run(git(&requested.path).args(["checkout", "--detach"]));
        commit(&requested.path, "unreferenced");
        let detached = list(&repo)
            .unwrap()
            .into_iter()
            .find(|t| t.id == requested.id)
            .unwrap();
        assert!(
            remove(&repo, &detached)
                .unwrap_err()
                .to_string()
                .contains("detached")
        );
        run(git(&requested.path).args(["tag", "keep-detached"]));
        let stale_missing = Worktree {
            prunable: true,
            ..detached.clone()
        };
        assert!(remove(&repo, &stale_missing).is_err());
        assert!(requested.path.exists());
        remove(&repo, &detached).unwrap();
        run(git(&repo.root).args(["rev-parse", "--verify", "keep-detached^{commit}"]));
    }

    #[test]
    fn pruning_forgets_only_missing_checkouts_whose_removal_loses_nothing() {
        let (_directory, repository) = repository();
        let listed = || list(&repository).unwrap();
        let unguarded = |_: &Worktree| Ok(());
        let branches = |trees: &[Worktree]| -> Vec<String> {
            let mut names: Vec<_> = trees.iter().map(|tree| tree.branch.clone()).collect();
            names.sort();
            names
        };

        let live = create(&repository, "live", None).unwrap();
        let gone = create(&repository, "gone", None).unwrap();
        let emptied = create(&repository, "emptied", None).unwrap();
        let replaced = create(&repository, "replaced", None).unwrap();
        let locked = create(&repository, "locked", None).unwrap();
        let open = create(&repository, "open", None).unwrap();
        let detached = create(&repository, "detached", None).unwrap();
        run(git(&detached.path).args(["checkout", "--detach"]));
        commit(&detached.path, "held by nothing");
        run(git(&repository.root)
            .args(["worktree", "lock"])
            .arg(&locked.path));
        for tree in [&gone, &locked, &open, &detached] {
            fs::remove_dir_all(&tree.path).unwrap();
        }
        // Emptied, and replaced by a folder that is no checkout: only the first is nobody's.
        for tree in [&emptied, &replaced] {
            fs::remove_dir_all(&tree.path).unwrap();
            fs::create_dir(&tree.path).unwrap();
        }
        fs::write(replaced.path.join("notes"), "someone's file").unwrap();

        let trees = listed();
        // Neither folder is a checkout to inspect, and only the empty one can go.
        let entry = |tree: &Worktree| trees.iter().find(|t| t.id == tree.id).unwrap();
        assert!(loss(&repository, entry(&emptied)).unwrap().is_none());
        assert!(loss(&repository, entry(&replaced)).unwrap().is_none());
        let refusal = format!("{:#}", remove(&repository, entry(&replaced)).unwrap_err());
        assert!(refusal.contains("holds other files"), "{refusal}");
        let pruned = prune(
            &repository,
            &trees,
            |tree| tree.path == open.path,
            unguarded,
        );
        assert_eq!(branches(&pruned), ["emptied", "gone"]);
        assert!(!emptied.path.exists() && replaced.path.join("notes").is_file());
        let left = listed();
        assert_eq!(left.len(), 6, "{left:?}");
        assert!(left.iter().any(|tree| tree.id == live.id && !tree.prunable));
        // Every branch outlives its checkout.
        for branch in ["gone", "emptied"] {
            run(git(&repository.root).args([
                "show-ref",
                "--verify",
                &format!("refs/heads/{branch}"),
            ]));
        }

        // The tab closed: its checkout goes too. A refused guard keeps what it guards.
        let refused = |_: &Worktree| -> Result<()> { bail!("a check is running") };
        assert!(prune(&repository, &left, |_| false, refused).is_empty());
        let pruned = prune(&repository, &left, |_| false, unguarded);
        assert_eq!(branches(&pruned), ["open"]);
        // What is left would lose a commit, is locked, or is not Crit's to delete.
        let left = listed();
        assert!(prune(&repository, &left, |_| false, unguarded).is_empty());
        assert_eq!(listed().len(), 5);
    }

    #[test]
    fn a_removal_tells_what_it_would_lose_and_only_discard_deletes_it() {
        let (_directory, repository) = repository();
        let current = |tree: &Worktree| {
            let trees = list(&repository).unwrap();
            trees.into_iter().find(|t| t.id == tree.id).unwrap()
        };
        fs::write(repository.root.join("tracked"), "first").unwrap();
        fs::write(repository.root.join("moved"), "a file to rename").unwrap();
        run(git(&repository.root).args(["add", "tracked", "moved"]));
        commit(&repository.root, "files");

        // Uncommitted files: an edit, an untracked file and a staged rename, once each.
        let tree = create(&repository, "feature/a", None).unwrap();
        assert!(loss(&repository, &tree).unwrap().is_none());
        fs::write(tree.path.join("tracked"), "edited").unwrap();
        fs::write(tree.path.join("new file"), "untracked").unwrap();
        run(git(&tree.path).args(["mv", "moved", "renamed"]));
        let found = loss(&repository, &tree).unwrap();
        assert_eq!((found.files, found.commits), (3, 0));
        assert!(remove(&repository, &tree).is_err() && tree.path.join("new file").exists());
        discard(&repository, &tree).unwrap();
        assert!(!tree.path.exists());
        run(git(&repository.root).args(["show-ref", "--verify", "refs/heads/feature/a"]));

        // Commits that only a detached HEAD holds, whether or not the checkout is still there.
        let tree = create(&repository, "feature/b", None).unwrap();
        run(git(&tree.path).args(["checkout", "--detach"]));
        assert!(loss(&repository, &current(&tree)).unwrap().is_none());
        commit(&tree.path, "one");
        commit(&tree.path, "two");
        let detached = current(&tree);
        let found = loss(&repository, &detached).unwrap();
        assert_eq!((found.files, found.commits), (0, 2));
        fs::remove_dir_all(&tree.path).unwrap();
        let missing = current(&tree);
        assert!(missing.prunable);
        assert_eq!(loss(&repository, &missing).unwrap(), found);
        assert!(remove(&repository, &missing).is_err());
        // A lock is not among what a discard overrides.
        run(git(&repository.root)
            .args(["worktree", "lock", "--"])
            .arg(&tree.path));
        assert!(discard(&repository, &current(&tree)).is_err());
        run(git(&repository.root)
            .args(["worktree", "unlock", "--"])
            .arg(&tree.path));
        discard(&repository, &missing).unwrap();
        assert_eq!(list(&repository).unwrap().len(), 1);
    }

    #[test]
    fn removal_refuses_unwritable_directories_and_keeps_checkout() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (_directory, repository) = repository();
        fs::create_dir_all(repository.common_dir.join("info")).unwrap();
        fs::write(repository.common_dir.join("info/exclude"), "data/\n").unwrap();
        let tree = create(&repository, "db", None).unwrap();
        let data = tree.path.join("data/pg");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("PG_VERSION"), "17").unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o500)).unwrap();
        let refused = remove(&repository, &tree);
        let registered = list(&repository)
            .unwrap()
            .iter()
            .any(|listed| listed.id == tree.id);
        // Restore access before asserting so a failure still lets the directory go.
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
        let error = refused.unwrap_err().to_string();
        assert!(error.contains("not writable"), "{error}");
        assert!(registered && tree.path.join(".git").exists());
        assert!(data.join("PG_VERSION").exists());
        let parent = tree.path.parent().unwrap();
        let permissions = fs::metadata(parent).unwrap().permissions();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o500)).unwrap();
        let refused = remove(&repository, &tree);
        fs::set_permissions(parent, permissions).unwrap();
        assert!(refused.unwrap_err().to_string().contains("not writable"));
        assert!(tree.path.join(".git").exists() && data.join("PG_VERSION").exists());
        remove(&repository, &tree).unwrap();
        assert!(!tree.path.exists());
    }

    #[test]
    fn inaccessible_worktree_does_not_break_listing() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (directory, repository) = repository();
        let parent = directory.path().join("mnt");
        fs::create_dir(&parent).unwrap();
        checked(
            git(&repository.root)
                .args(["worktree", "add", "-b", "far"])
                .arg(parent.join("far")),
            "create distant checkout",
        )
        .unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
        let trees = list(&repository);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(trees.unwrap().len(), 2);
    }

    fn run(command: &mut Command) {
        checked(command, "change test repository").unwrap();
    }

    #[test]
    fn clones_and_worktrees_share_an_identity_that_a_shallow_clone_lacks() {
        let (directory, repository) = repository();
        commit(&repository.root, "second");
        let (main, first) = identity(&repository).unwrap();
        assert_eq!(main, repository.root);
        assert_eq!(first.len(), 40);

        let linked = directory.path().join("linked");
        run(git(&repository.root)
            .args(["worktree", "add", "-q", "-b", "topic"])
            .arg(&linked));
        assert_eq!(
            identity(&discover(&linked).unwrap()).unwrap(),
            (main, first.clone())
        );

        let clone = directory.path().join("clone");
        run(git(directory.path())
            .args(["clone", "-q"])
            .arg(&repository.root)
            .arg(&clone));
        assert_eq!(
            identity(&discover(&clone).unwrap()).unwrap(),
            (fs::canonicalize(&clone).unwrap(), first)
        );

        let shallow = directory.path().join("shallow");
        run(git(directory.path())
            .args(["clone", "-q", "--depth", "1"])
            .arg(format!("file://{}", repository.root.display()))
            .arg(&shallow));
        let error = identity(&discover(&shallow).unwrap()).unwrap_err();
        assert!(error.to_string().contains("shallow"), "{error}");
    }

    fn commit(checkout: &Path, message: &str) {
        run(git(checkout).args([
            "-c",
            "user.name=Crit Test",
            "-c",
            "user.email=crit@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            message,
        ]));
    }

    fn listed_paths(repository: &Repository) -> Vec<PathBuf> {
        list(repository)
            .unwrap()
            .into_iter()
            .map(|tree| tree.path)
            .collect()
    }

    fn assert_changes(repository: &Repository, label: &str, change: impl FnOnce()) {
        let mut cache = ListingCache::default();
        assert!(cache.refresh(repository).unwrap().is_some(), "{label}");
        assert_eq!(
            cache.refresh(repository).unwrap(),
            None,
            "{label}: initially idle"
        );
        change();
        assert_eq!(
            cache.refresh(repository).unwrap(),
            Some(list(repository).unwrap()),
            "{label}"
        );
    }

    #[test]
    fn fingerprint_sees_every_change_the_listing_shows() {
        let (directory, repository) = repository();
        let root = &repository.root;
        assert_changes(&repository, "commit", || commit(root, "second"));
        assert_changes(&repository, "switch -c", || {
            run(git(root).args(["switch", "-c", "topic"]))
        });
        assert_changes(&repository, "branch -m", || {
            run(git(root).args(["branch", "-m", "renamed"]))
        });
        let linked = directory.path().join("linked");
        assert_changes(&repository, "worktree add", || {
            run(git(root)
                .args(["worktree", "add", "-b", "feature/x", "--"])
                .arg(&linked))
        });
        assert_changes(&repository, "commit in a linked checkout", || {
            commit(&linked, "linked")
        });
        assert_changes(&repository, "detached linked checkout", || {
            run(git(&linked).args(["checkout", "--detach"]))
        });
        assert_changes(&repository, "worktree lock", || {
            run(git(root).args(["worktree", "lock", "--"]).arg(&linked))
        });
        assert_changes(&repository, "worktree unlock", || {
            run(git(root).args(["worktree", "unlock", "--"]).arg(&linked))
        });
        let moved = directory.path().join("moved");
        assert_changes(&repository, "worktree move", || {
            run(git(root)
                .args(["worktree", "move", "--"])
                .arg(&linked)
                .arg(&moved))
        });
        assert_changes(&repository, "worktree remove", || {
            run(git(root).args(["worktree", "remove", "--"]).arg(&moved))
        });
        let deleted = directory.path().join("deleted");
        run(git(root)
            .args(["worktree", "add", "-b", "deleted", "--"])
            .arg(&deleted));
        assert_changes(&repository, "checkout deleted outside Git", || {
            fs::remove_dir_all(&deleted).unwrap()
        });
        assert!(list(&repository).unwrap()[1].prunable);
        assert_changes(&repository, "worktree prune", || {
            run(git(root).args(["worktree", "prune"]))
        });
    }

    #[test]
    fn fingerprint_ignores_work_that_leaves_the_listing_alone() {
        let (directory, repository) = repository();
        let linked = directory.path().join("linked");
        run(git(&repository.root)
            .args(["worktree", "add", "-b", "linked", "--"])
            .arg(&linked));
        let paths = listed_paths(&repository);
        let mut cache = ListingCache::default();
        assert!(cache.refresh(&repository).unwrap().is_some());
        // Agents and shell prompts do this all the time: it rewrites indexes and both roots.
        for checkout in [&repository.root, &linked] {
            fs::write(checkout.join("new file"), "contents").unwrap();
            run(git(checkout).args(["add", "--", "new file"]));
            run(git(checkout).args(["status", "--porcelain"]));
        }
        assert_eq!(listed_paths(&repository), paths);
        assert_eq!(cache.refresh(&repository).unwrap(), None);
    }

    #[test]
    fn fingerprint_sees_reftable_updates() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        fs::create_dir(&root).unwrap();
        // Git before 2.45 has no reftable backend.
        if checked(
            git(&root).args(["init", "-b", "main", "--ref-format=reftable"]),
            "init reftable repository",
        )
        .is_err()
        {
            return;
        }
        commit(&root, "initial");
        let repository = discover(&root).unwrap();
        assert_changes(&repository, "commit", || commit(&root, "second"));
        assert_changes(&repository, "switch -c", || {
            run(git(&root).args(["switch", "-c", "topic"]))
        });
        let linked = directory.path().join("linked");
        assert_changes(&repository, "worktree add", || {
            run(git(&root)
                .args(["worktree", "add", "-b", "linked", "--"])
                .arg(&linked))
        });
        assert_changes(&repository, "commit in a linked checkout", || {
            commit(&linked, "linked")
        });
        assert_changes(&repository, "detached linked checkout", || {
            run(git(&linked).args(["checkout", "--detach"]))
        });
    }

    #[test]
    fn listing_cache_lists_again_after_a_change_or_the_safety_interval() {
        let (directory, repository) = repository();
        let mut cache = ListingCache::default();
        let start = Instant::now();
        let just_before = |time: Instant| time + LISTING_REFRESH - Duration::from_millis(1);
        assert_eq!(
            cache.refresh_at(&repository, start).unwrap(),
            Some(list(&repository).unwrap())
        );
        assert_eq!(cache.refresh_at(&repository, start).unwrap(), None);
        assert_eq!(
            cache.refresh_at(&repository, just_before(start)).unwrap(),
            None
        );
        commit(&repository.root, "second");
        let listed = cache.refresh_at(&repository, start).unwrap();
        assert_eq!(listed, Some(list(&repository).unwrap()));
        assert_eq!(cache.refresh_at(&repository, start).unwrap(), None);
        // A new checkout is stamped with its own listing: no second listing follows.
        run(git(&repository.root)
            .args(["worktree", "add", "-b", "linked", "--"])
            .arg(directory.path().join("linked")));
        let later = start + Duration::from_secs(1);
        assert_eq!(
            cache.refresh_at(&repository, later).unwrap().unwrap().len(),
            2
        );
        assert_eq!(cache.refresh_at(&repository, later).unwrap(), None);
        assert_eq!(
            cache.refresh_at(&repository, just_before(later)).unwrap(),
            None
        );
        assert!(
            cache
                .refresh_at(&repository, later + LISTING_REFRESH)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn listing_cache_retries_a_failed_listing() {
        let (_directory, repository) = repository();
        let mut cache = ListingCache::default();
        assert!(cache.refresh(&repository).unwrap().is_some());
        let config = repository.common_dir.join("config");
        let valid = fs::read(&config).unwrap();
        fs::write(&config, "[broken").unwrap();
        assert!(cache.refresh(&repository).is_err());
        // Nothing changed since the failure, and Git is still asked.
        assert!(cache.refresh(&repository).is_err());
        fs::write(&config, valid).unwrap();
        assert!(cache.refresh(&repository).unwrap().is_some());
        assert_eq!(cache.refresh(&repository).unwrap(), None);
    }

    #[test]
    fn listing_cache_tracks_packed_refs_and_retargeted_symbolic_refs() {
        let (_directory, repository) = repository();
        let root = &repository.root;
        let base = list(&repository).unwrap()[0].head.clone();
        commit(root, "second");
        let tip = list(&repository).unwrap()[0].head.clone();
        run(git(root).args(["branch", "other", &base]));
        run(git(root).args(["symbolic-ref", "refs/heads/alias", "refs/heads/main"]));
        run(git(root).args(["symbolic-ref", "HEAD", "refs/heads/alias"]));
        run(git(root).args(["pack-refs", "--all"]));
        assert!(!repository.common_dir.join("refs/heads/main").exists());

        let mut cache = ListingCache::default();
        assert_eq!(cache.refresh(&repository).unwrap().unwrap()[0].head, tip);
        assert_eq!(cache.refresh(&repository).unwrap(), None);
        // The packed target gets a loose override; the intermediate symbolic ref stays put.
        run(git(root).args(["update-ref", "refs/heads/main", &base]));
        assert_eq!(cache.refresh(&repository).unwrap().unwrap()[0].head, base);
        run(git(root).args(["symbolic-ref", "refs/heads/alias", "refs/heads/other"]));
        assert_eq!(
            cache.refresh(&repository).unwrap().unwrap()[0].branch,
            "other"
        );
        run(git(root).args(["update-ref", "refs/heads/main", &tip]));
        assert_eq!(cache.refresh(&repository).unwrap(), None);
        run(git(root).args(["update-ref", "refs/heads/other", &tip]));
        assert_eq!(cache.refresh(&repository).unwrap().unwrap()[0].head, tip);
        run(git(root).args(["pack-refs", "--all"]));
        assert_eq!(
            cache.refresh(&repository).unwrap(),
            Some(list(&repository).unwrap())
        );
        assert_eq!(cache.refresh(&repository).unwrap(), None);
    }

    #[test]
    fn listing_cache_delegates_legacy_symbolic_links_to_git() {
        let (_directory, repository) = repository();
        std::os::unix::fs::symlink(
            "refs/heads/main",
            repository.common_dir.join("refs/heads/alias"),
        )
        .unwrap();
        run(git(&repository.root).args(["symbolic-ref", "HEAD", "refs/heads/alias"]));
        let mut cache = ListingCache::default();
        let first = cache.refresh(&repository).unwrap().unwrap().remove(0);
        assert_eq!(first.branch, "main");
        commit(&repository.root, "second");
        let fresh = cache.refresh(&repository).unwrap().unwrap().remove(0);
        assert_ne!(fresh.head, first.head);
    }

    #[test]
    fn listing_cache_ignores_thousands_of_unrelated_loose_refs() {
        let (_directory, repository) = repository();
        let head = list(&repository).unwrap().remove(0).head;
        let bulk = repository.common_dir.join("refs/heads/bulk");
        fs::create_dir(&bulk).unwrap();
        for index in 0..FINGERPRINT_ENTRIES {
            fs::write(bulk.join(index.to_string()), format!("{head}\n")).unwrap();
        }
        let mut cache = ListingCache::default();
        assert!(cache.refresh(&repository).unwrap().is_some());
        assert_eq!(cache.refresh(&repository).unwrap(), None);
        fs::remove_file(bulk.join("230")).unwrap();
        assert_eq!(cache.refresh(&repository).unwrap(), None);
        commit(&repository.root, "new checked-out head");
        assert_eq!(
            cache.refresh(&repository).unwrap(),
            Some(list(&repository).unwrap())
        );
    }
}
