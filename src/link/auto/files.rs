//! The same path policy applies to discovery, outgoing reads and incoming writes.
//! A missing manifest entry is never sufficient permission to create a file.
use crate::{link::store::random_hex, worktree};
use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{
        AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, mkdirat, open, openat, renameat_with,
        statat, unlinkat,
    },
    io::Errno,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, Permissions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    process::Stdio,
};

pub(super) const MAX_FILE: usize = 16 << 20;
const MAX_FILES: usize = 16_384;
const MAX_ENTRIES: usize = 65_536;
const MAX_BYTES: u64 = 256 << 20;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Stamp {
    pub(super) hash: String,
    pub(super) executable: bool,
    pub(super) size: u64,
    /// Only meaningful on the device where the file was scanned.
    pub(super) clean: bool,
}

fn hash(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn allowed(name: &str) -> bool {
    const SKIP: &[&str] = &[
        "node_modules",
        "target",
        "dist",
        "build",
        "vendor",
        "coverage",
        "__pycache__",
        "venv",
        "deriveddata",
        "pods",
        "authorized_keys",
    ];
    const PRIVATE: &[&str] = &[
        "credentials",
        "secrets",
        "secret",
        "tokens",
        "token",
        "passwords",
        "id_rsa",
        "id_ecdsa",
        "id_dsa",
        "id_ed25519",
        "service-account",
        "service_account",
    ];
    name.len() <= 1024
        && name.split('/').count() <= 48
        && !name.contains(['\\', ':'])
        // Older Mac filesystems can ignore some Unicode formatting characters
        // during lookup. They cannot be used to disguise a leading dot.
        && !name.chars().any(|c| c.is_control() || matches!(c,
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
        && name.split('/').all(|part| {
            if part.is_empty() || part.starts_with('.') || part.len() > 255 {
                return false;
            }
            let lower = part.to_ascii_lowercase();
            !SKIP.contains(&lower.as_str())
                && !PRIVATE.contains(&lower.split('.').next().unwrap())
                && !matches!(
                    lower.rsplit('.').next().unwrap(),
                    "env" | "pem" | "key" | "p12" | "pfx" | "jks" | "keystore" | "kdbx" | "pyc"
                )
                && !lower.contains(".env.")
        })
}

pub(super) fn validate(name: &str, stamp: &Stamp) -> Result<()> {
    ensure!(allowed(name), "unsafe sync path");
    ensure!(
        stamp.size <= MAX_FILE as u64 && crate::link::valid_hex(&stamp.hash, 64),
        "invalid sync file description"
    );
    Ok(())
}

// Open each component relative to the directory we already checked. This also
// protects an initially safe path replaced with a symlink between sync rounds.
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn kind(parent: &File, leaf: &str) -> Result<Option<FileType>> {
    match statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(FileType::from_raw_mode(stat.st_mode))),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn base(root: &Path, git: bool) -> Result<File> {
    let dir = File::from(open(root, DIR_FLAGS, Mode::empty())?);
    ensure!(
        if git {
            matches!(
                kind(&dir, ".git")?,
                Some(FileType::Directory | FileType::RegularFile)
            )
        } else {
            !nested(&dir)?
        },
        "sync folder changed"
    );
    Ok(dir)
}

fn nested(dir: &File) -> Result<bool> {
    Ok(kind(dir, ".git")?.is_some()
        || kind(dir, ".hg")?.is_some()
        || kind(dir, ".svn")?.is_some()
        || (kind(dir, "HEAD")?.is_some()
            && kind(dir, "objects")?.is_some()
            && kind(dir, "refs")?.is_some()))
}

fn parent<'a>(
    root: &Path,
    git: bool,
    name: &'a str,
    create: bool,
) -> Result<Option<(File, &'a str)>> {
    ensure!(allowed(name), "unsafe sync path");
    let mut dir = base(root, git)?;
    let mut components = name.split('/');
    let leaf = components.next_back().unwrap();
    for part in components {
        match kind(&dir, part)? {
            None if !create => return Ok(None),
            None => mkdirat(&dir, part, Mode::RWXU)?,
            Some(FileType::Directory) => (),
            _ => bail!("unsafe sync parent"),
        }
        dir = openat(&dir, part, DIR_FLAGS, Mode::empty())?.into();
        ensure!(!nested(&dir)?, "nested repository");
    }
    Ok(Some((dir, leaf)))
}

fn load(dir: &File, leaf: &str) -> Result<(Stamp, Vec<u8>, u32)> {
    ensure!(
        kind(dir, leaf)? == Some(FileType::RegularFile),
        "expected a regular file"
    );
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW;
    let file = File::from(openat(dir, leaf, flags, Mode::empty())?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= MAX_FILE as u64,
        "unsupported sync file"
    );
    let mut data = Vec::with_capacity(meta.len() as usize);
    (&file).take(MAX_FILE as u64 + 1).read_to_end(&mut data)?;
    let end = file.metadata()?;
    ensure!(
        data.len() as u64 == meta.len()
            && end.len() == meta.len()
            && meta.modified()? == end.modified()?
            && end.mode() == meta.mode()
            && end.nlink() == 1,
        "file changed during sync"
    );
    let stamp = Stamp {
        hash: hash(&data),
        size: meta.len(),
        executable: meta.mode() & 0o111 != 0,
        clean: false,
    };
    Ok((stamp, data, meta.mode() & 0o777))
}

// Cap both subprocess output and directory traversal before allocating a manifest.
fn listing(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut child = worktree::git(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(["--no-optional-locks", "--literal-pathspecs"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()?;
    let mut data = Vec::new();
    let count = child
        .stdout
        .take()
        .unwrap()
        .take((8 << 20) + 1)
        .read_to_end(&mut data);
    let status = child.wait()?;
    ensure!(
        count? <= 8 << 20 && status.success(),
        "cannot list files for sync"
    );
    Ok(data)
}

fn git_files(root: &Path) -> Result<BTreeMap<String, bool>> {
    let mut files = BTreeMap::new();
    let paths = listing(
        root,
        &[
            "ls-files",
            "-zv",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    for entry in paths.split(|b| *b == 0) {
        // Exclude conflicts, assume-unchanged and skip-worktree entries.
        if let [flag @ (b'H' | b'?'), b' ', path @ ..] = entry
            && let Ok(name) = std::str::from_utf8(path)
            && allowed(name)
        {
            files.insert(name.to_owned(), *flag == b'H');
            ensure!(files.len() <= MAX_FILES, "too many sync files");
        }
    }
    // Even an explicitly tracked file may have become private since it was added.
    let ignored = listing(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--ignored",
            "--exclude-standard",
        ],
    )?;
    for name in ignored
        .split(|b| *b == 0)
        .filter_map(|p| std::str::from_utf8(p).ok())
    {
        files.remove(name);
    }
    Ok(files)
}

#[derive(Default)]
struct Scan {
    git: Option<BTreeMap<String, bool>>,
    files: BTreeMap<String, Stamp>,
    entries: usize,
    bytes: u64,
}

impl Scan {
    fn visit(&mut self, dir: &File, prefix: &str) -> Result<()> {
        for entry in Dir::read_from(dir)? {
            self.entries += 1;
            ensure!(self.entries <= MAX_ENTRIES, "too many sync entries");
            let entry = entry?;
            let Ok(leaf) = entry.file_name().to_str() else {
                continue;
            };
            let name = format!("{prefix}{leaf}");
            if !allowed(&name) {
                continue;
            }
            match kind(dir, leaf)? {
                Some(FileType::Directory) => {
                    let prefix = format!("{name}/");
                    if let Some(files) = &self.git
                        && !files
                            .range(prefix.clone()..)
                            .next()
                            .is_some_and(|(p, _)| p.starts_with(&prefix))
                    {
                        continue;
                    }
                    let child = File::from(openat(dir, leaf, DIR_FLAGS, Mode::empty())?);
                    if !nested(&child)? {
                        self.visit(&child, &prefix)?;
                    }
                }
                Some(FileType::RegularFile) => {
                    let clean = if let Some(files) = &self.git {
                        let Some(clean) = files.get(&name) else {
                            continue;
                        };
                        *clean
                    } else {
                        false
                    };
                    let stat = statat(dir, leaf, AtFlags::SYMLINK_NOFOLLOW)?;
                    if stat.st_nlink != 1 || stat.st_size > MAX_FILE as i64 {
                        continue;
                    }
                    let (mut stamp, _, _) = load(dir, leaf)?;
                    self.bytes += stamp.size;
                    ensure!(
                        self.files.len() < MAX_FILES && self.bytes <= MAX_BYTES,
                        "sync folder exceeds size limit"
                    );
                    stamp.clean = clean;
                    self.files.insert(name, stamp);
                }
                _ => (),
            }
        }
        Ok(())
    }
}

pub(super) fn scan(root: &Path, git: bool) -> Result<BTreeMap<String, Stamp>> {
    let dir = base(root, git)?;
    let mut scan = Scan {
        git: git.then(|| git_files(root)).transpose()?,
        ..Scan::default()
    };
    scan.visit(&dir, "")?;
    if git {
        // Count staged and unstaged edits. Untracked files started dirty.
        let status = listing(
            root,
            &["status", "--porcelain=v1", "-z", "--no-renames", "-uno"],
        )?;
        for item in status.split(|b| *b == 0) {
            if let Some(path) = item.get(3..).and_then(|p| std::str::from_utf8(p).ok())
                && let Some(stamp) = scan.files.get_mut(path)
            {
                stamp.clean = false;
            }
        }
    }
    Ok(scan.files)
}

fn ignored(root: &Path, name: &str) -> Result<bool> {
    let status = worktree::git(root)
        .args(["check-ignore", "--no-index", "--quiet", "--", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("cannot check ignore rules"),
    }
}

pub(super) fn absent(root: &Path, git: bool, name: &str) -> Result<bool> {
    if !allowed(name) {
        return Ok(false);
    }
    let safe = match parent(root, git, name, false) {
        Ok(Some((dir, leaf))) => kind(&dir, leaf)?.is_none(),
        Ok(None) => true,
        Err(_) => false,
    };
    if !safe || !git {
        return Ok(safe);
    }
    // A staged or unstaged deletion is a local edit. Respect sparse checkouts too.
    Ok(!ignored(root, name)?
        && listing(
            root,
            &["ls-files", "-z", "--cached", "--with-tree=HEAD", "--", name],
        )?
        .is_empty())
}

fn matches(actual: &Stamp, expected: &Stamp) -> bool {
    actual.size == expected.size
        && actual.hash == expected.hash
        && actual.executable == expected.executable
}

pub(super) fn read(root: &Path, git: bool, name: &str, expected: &Stamp) -> Result<Vec<u8>> {
    validate(name, expected)?;
    let (dir, leaf) = parent(root, git, name, false)?.context("missing sync file")?;
    ensure!(!git || !ignored(root, name)?, "file is ignored");
    let (actual, data, _) = load(&dir, leaf)?;
    ensure!(matches(&actual, expected), "file changed during sync");
    Ok(data)
}

pub(super) fn install(
    root: &Path,
    git: bool,
    name: &str,
    before: Option<&Stamp>,
    after: &Stamp,
    data: &[u8],
) -> Result<()> {
    validate(name, after)?;
    ensure!(
        data.len() as u64 == after.size && hash(data) == after.hash,
        "invalid file contents"
    );
    if before.is_none() {
        ensure!(absent(root, git, name)?, "destination is unavailable");
    }
    let (dir, leaf) = parent(root, git, name, before.is_none())?.context("missing sync parent")?;
    ensure!(!git || !ignored(root, name)?, "file is ignored");
    let previous_mode = if let Some(expected) = before {
        let (actual, _, mode) = load(&dir, leaf)?;
        ensure!(matches(&actual, expected), "file changed during sync");
        mode
    } else {
        0o600
    };
    let mode = if after.executable {
        previous_mode | 0o100
    } else {
        previous_mode & !0o111
    };
    let staging = format!(".crit-sync-{}", random_hex::<16>()?);
    let mut file = File::from(openat(
        &dir,
        &*staging,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )?);
    let mut write = || -> Result<()> {
        file.write_all(data)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        let flags = if before.is_some() {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        renameat_with(&dir, &*staging, &dir, leaf, flags)?;
        Ok(())
    };
    if let Err(error) = write() {
        let _ = unlinkat(&dir, &*staging, AtFlags::empty());
        return Err(error);
    }
    if let Some(expected) = before {
        // An editor may save between the original hash check and our exchange.
        // Check the *displaced* file before removing it, rolling back on a race.
        if !load(&dir, &staging)
            .is_ok_and(|(s, _, old)| matches(&s, expected) && old == previous_mode)
        {
            if load(&dir, leaf).is_ok_and(|(s, _, _)| matches(&s, after)) {
                renameat_with(&dir, &*staging, &dir, leaf, RenameFlags::EXCHANGE)?;
                if load(&dir, &staging).is_ok_and(|(s, _, _)| matches(&s, after)) {
                    unlinkat(&dir, &*staging, AtFlags::empty())?;
                }
            } else {
                bail!("concurrent edits preserved in {staging}");
            }
            bail!("file changed during sync");
        }
        unlinkat(&dir, &*staging, AtFlags::empty())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn stamp(bytes: &[u8]) -> Stamp {
        Stamp {
            size: bytes.len() as u64,
            executable: false,
            clean: false,
            hash: hash(bytes),
        }
    }

    #[test]
    fn plain_files_are_atomic_and_newer_edits_survive() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let old = stamp(b"old");
        let mut new = stamp(b"new");
        new.executable = true;
        let name = "src/file with spaces";
        assert!(absent(root, false, name)?);
        install(root, false, name, None, &old, b"old")?;
        assert_eq!(scan(root, false)?[name], old);
        assert!(install(root, false, name, None, &new, b"new").is_err());
        assert!(install(root, false, name, Some(&old), &new, b"bad").is_err());
        assert_eq!(read(root, false, name, &old)?, b"old");
        install(root, false, name, Some(&old), &new, b"new")?;
        assert_eq!(scan(root, false)?[name], new);
        fs::write(root.join(name), b"editor saved")?;
        assert!(read(root, false, name, &new).is_err());
        assert!(install(root, false, name, Some(&new), &old, b"old").is_err());
        assert_eq!(fs::read(root.join(name))?, b"editor saved");
        assert_eq!(fs::read_dir(root.join("src"))?.count(), 1);
        Ok(())
    }

    #[test]
    fn both_sides_exclude_private_paths_links_and_nested_projects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let other = tempfile::tempdir()?;
        fs::write(other.path().join("secret"), b"data")?;
        symlink(other.path(), root.join("outside"))?;
        symlink(other.path().join("secret"), root.join("link"))?;
        fs::hard_link(other.path().join("secret"), root.join("alias"))?;
        fs::create_dir_all(root.join("other/.git"))?;
        fs::write(root.join("other/file"), b"data")?;
        fs::write(root.join(".env"), b"data")?;
        fs::write(root.join("private.pem"), b"data")?;
        assert!(scan(root, false)?.is_empty());
        let expected = stamp(b"data");
        for name in [
            "",
            "/bad",
            "../bad",
            "a//b",
            "a/./file",
            "a/../file",
            "line\nbreak",
            ".GiT/config",
            "\u{200c}.git/config",
            ".env",
            "private.pem",
            "credentials.json",
            "node_modules/a",
            "target/dir",
            "outside/secret",
            "outside/new",
            "link",
            "alias",
            "other/file",
            "other/new",
        ] {
            assert!(!absent(root, false, name)?, "{name}");
            assert!(read(root, false, name, &expected).is_err(), "{name}");
            assert!(
                install(root, false, name, None, &expected, b"data").is_err(),
                "{name}"
            );
        }
        assert!(!other.path().join("new").exists());
        Ok(())
    }

    #[test]
    fn git_respects_ignored_files_index_changes_and_deletions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let git = |args: &[&str]| -> Result<()> {
            worktree::checked(
                worktree::git(root)
                    .args([
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.invalid",
                        "-c",
                        "commit.gpgsign=false",
                        "-c",
                        "core.hooksPath=/dev/null",
                    ])
                    .args(args),
                "test Git",
            )?;
            Ok(())
        };
        git(&["init", "-q", "-b", "main"])?;
        for name in [
            "unchanged",
            "edit",
            "staged",
            "deleted",
            "removed",
            "build.rs",
            "hidden",
        ] {
            fs::write(root.join(name), b"base")?;
        }
        git(&["add", "."])?;
        git(&["commit", "-qm", "base"])?;
        fs::write(root.join("edit"), b"edit")?;
        fs::write(root.join("staged"), b"staged")?;
        git(&["add", "staged"])?;
        git(&["rm", "removed"])?;
        fs::remove_file(root.join("deleted"))?;
        fs::write(root.join("untracked"), b"new")?;
        fs::write(root.join(".gitignore"), "hidden\nignored*\n")?;
        fs::write(root.join("ignored"), b"ignored")?;
        let list = scan(root, true)?;
        assert!(list["unchanged"].clean && list["build.rs"].clean);
        assert!(!list["staged"].clean && !list["edit"].clean && !list["untracked"].clean);
        assert_eq!(list.len(), 5);
        let added = stamp(b"added");
        for name in ["hidden", "ignored", "ignored-new", "deleted", "removed"] {
            assert!(!absent(root, true, name)?, "{name}");
            assert!(install(root, true, name, None, &added, b"added").is_err());
        }
        install(root, true, "new/file", None, &added, b"added")?;
        assert_eq!(read(root, true, "new/file", &added)?, b"added");
        fs::write(root.join(".gitignore"), "new/\n")?;
        assert!(read(root, true, "new/file", &added).is_err());
        assert!(
            install(
                root,
                true,
                "new/file",
                Some(&added),
                &stamp(b"next"),
                b"next"
            )
            .is_err()
        );
        Ok(())
    }
}
