//! Exchange the missing history of the current branch only. Normal handoffs
//! can create worktrees and publish commits. A background check does neither.
use super::Wire;
use crate::{link::valid_hex, worktree};
use anyhow::{Context, Result, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path, process::Command};

const MAX_BUNDLE: usize = 64 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub(super) struct Head {
    pub(super) branch: String,
    pub(super) commit: String,
    pub(super) origin: Option<String>,
}

impl Head {
    pub(super) fn compatible(&self, other: &Self) -> Result<()> {
        ensure!(self.branch == other.branch, "different Git branches");
        ensure!(self.origin == other.origin, "different Git origins");
        ensure!(
            self.commit.len() == other.commit.len()
                && matches!(self.commit.len(), 40 | 64)
                && valid_hex(&other.commit, self.commit.len()),
            "invalid Git commit"
        );
        Ok(())
    }
}

fn git(root: &Path) -> Command {
    let mut cmd = worktree::git(root);
    cmd.env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "submodule.recurse=false",
            "-c",
            "merge.autoStash=false",
            "-c",
            "transfer.fsckObjects=true",
            "-c",
            "protocol.allow=never",
        ]);
    cmd
}

// Keep paths, URLs, commit messages and remote diagnostics out of link status.
fn output(cmd: &mut Command, message: &'static str) -> Result<Vec<u8>> {
    let result = cmd.output().context("cannot run Git")?;
    ensure!(result.status.success(), message);
    Ok(result.stdout)
}

pub(super) fn inspect(root: &Path) -> Result<Head> {
    inspect_index(root, false)
}

fn inspect_index(root: &Path, holding_lock: bool) -> Result<Head> {
    let name = output(
        git(root).args(["symbolic-ref", "--quiet", "HEAD"]),
        "detached Git checkout",
    )?;
    let branch = std::str::from_utf8(&name)?
        .trim_end_matches('\n')
        .strip_prefix("refs/heads/")
        .context("not a local branch")?;
    let info = output(
        git(root).args([
            "rev-parse",
            "--absolute-git-dir",
            "--verify",
            "HEAD^{commit}",
        ]),
        "Git checkout has no commits",
    )?;
    let (dir, id) = std::str::from_utf8(&info)?
        .trim_end_matches('\n')
        .rsplit_once('\n')
        .context("cannot inspect Git checkout")?;
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ] {
        ensure!(
            !Path::new(dir).join(marker).try_exists()?,
            "Git operation in progress"
        );
    }
    ensure!(
        (holding_lock || !Path::new(dir).join("index.lock").try_exists()?)
            && output(
                git(root).args(["ls-files", "--unmerged", "-z"]),
                "Cannot check Git index"
            )?
            .is_empty(),
        "Git index is busy or has conflicts"
    );
    Ok(Head {
        branch: branch.to_string(),
        commit: id.into(),
        origin: crate::hosting::sync_origin(root)?,
    })
}

fn ancestor(root: &Path, old: &Head, new: &Head) -> Result<bool> {
    Ok(git(root)
        .args(["merge-base", "--is-ancestor", &old.commit, &new.commit])
        .output()?
        .status
        .success())
}

fn verify_tip(root: &Path, bundle: &Path, expected: &Head) -> Result<()> {
    let refs = output(
        git(root).args(["bundle", "list-heads"]).arg(bundle),
        "invalid Git bundle",
    )?;
    ensure!(
        refs == format!("{} HEAD\n", expected.commit).as_bytes(),
        "unexpected Git bundle tip"
    );
    Ok(())
}

fn prepare(root: &Path, local: &Head, remote: &Head) -> Result<Vec<u8>> {
    let dir = tempfile::tempdir()?;
    let bundle = dir.path().join("history.bundle");
    output(
        git(root)
            .args(["bundle", "create"])
            .arg(&bundle)
            .arg(format!("{}..HEAD", remote.commit)),
        "cannot prepare Git history",
    )?;
    ensure!(
        fs::metadata(&bundle)?.len() <= MAX_BUNDLE as u64,
        "Git history too large"
    );
    verify_tip(root, &bundle, local)?;
    Ok(fs::read(bundle)?)
}

fn changes(root: &Path, index: Option<&Path>) -> Result<Vec<Vec<u8>>> {
    let mut command = git(root);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let status = output(
        command.args([
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ]),
        "cannot inspect local changes",
    )?;
    let mut records: Vec<_> = status
        .split(|&c| c == 0)
        .filter(|line| !line.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    records.sort_unstable();
    Ok(records)
}

pub(super) fn pristine(root: &Path) -> Result<bool> {
    Ok(changes(root, None)?.is_empty())
}

// Both machines already have exactly the same edits, and the other one just
// committed them. Use its tree as a temporary index. Never write a worktree
// file here, so even an editor saving during the update keeps its changes.
fn follow_saved_edits(
    root: &Path,
    local: &Head,
    remote: &Head,
    authorize: impl Fn() -> Result<()>,
) -> Result<()> {
    let dir = output(
        git(root).args(["rev-parse", "--absolute-git-dir"]),
        "cannot find Git directory",
    )?;
    let dir = Path::new(std::str::from_utf8(&dir)?.trim_end_matches('\n'));
    let index = dir.join("index");
    // Use Git's exact lock name with exclusive creation. Drop releases it on
    // every exit. Normal staging and checkouts cannot race the comparison.
    let _lock = tempfile::Builder::new()
        .prefix("index.lock")
        .rand_bytes(0)
        .tempfile_in(dir)
        .context("Git index is busy")?;
    let meta = index.symlink_metadata()?;
    ensure!(meta.is_file(), "invalid Git index");
    let mut expected = changes(root, None)?;
    for line in &mut expected {
        // Convert only *unstaged* edits to their expected staged status.
        // This also checks that incoming additions are not ignored locally.
        match line.get(..2) {
            Some(b"??") => line[..2].copy_from_slice(b"A "),
            Some(b" M" | b" D") => line.swap(0, 1),
            _ => anyhow::bail!("staged changes block fast-forward"),
        }
    }
    expected.sort_unstable();
    let temp = tempfile::tempdir_in(dir)?;
    let next = temp.path().join("index");
    output(
        git(root).env("GIT_INDEX_FILE", &next).args([
            "-c",
            "core.splitIndex=false",
            "read-tree",
            &remote.commit,
        ]),
        "cannot prepare Git index",
    )?;
    fs::set_permissions(&next, meta.permissions())?;
    authorize()?;
    ensure!(
        inspect_index(root, true)? == *local,
        "checkout changed during sync"
    );
    ensure!(
        !expected.is_empty() && expected == changes(root, Some(&next))?,
        "local changes block fast-forward"
    );
    // Install the prepared index before advancing the branch. Keep the
    // original index under lock until Git's compare-and-swap succeeds.
    let exchange = || renameat_with(CWD, &index, CWD, &next, RenameFlags::EXCHANGE);
    exchange().context("cannot install Git index")?;
    let result = output(
        git(root).args([
            "update-ref",
            "-m",
            "crit: fast-forward synchronized edits",
            &format!("refs/heads/{}", local.branch),
            &remote.commit,
            &local.commit,
        ]),
        "Git branch changed during sync",
    );
    if result.is_err() && exchange().is_err() {
        // Keep the previous index available for recovery on a filesystem fault.
        let _ = temp.keep();
        anyhow::bail!("could not restore Git index");
    }
    result.map(|_| ())
}

fn advance(
    root: &Path,
    local: &Head,
    remote: &Head,
    data: &[u8],
    authorize: impl Fn() -> Result<()>,
) -> Result<()> {
    // Unbundle imports objects without updating any refs, FETCH_HEAD or remotes.
    let mut bundle = tempfile::NamedTempFile::new()?;
    bundle.write_all(data)?;
    verify_tip(root, bundle.path(), remote)?;
    authorize()?;
    output(
        git(root).args(["bundle", "unbundle"]).arg(bundle.path()),
        "cannot import Git history",
    )?;
    ensure!(
        output(
            git(root).args(["cat-file", "-t", &remote.commit]),
            "invalid Git object"
        )? == b"commit\n"
            && ancestor(root, local, remote)?,
        "Git branches diverged"
    );

    // Never update a checkout in which Git might silently skip local edits.
    let entries = output(
        git(root).args(["ls-files", "-v", "-z"]),
        "cannot inspect Git index",
    )?;
    ensure!(
        entries
            .split(|&c| c == 0)
            .all(|entry| entry.is_empty() || entry.starts_with(b"H ")),
        "Git index has hidden changes"
    );
    // A normal fast-forward can leave unrelated untracked files in place.
    // Git reports nested repositories with a trailing slash, even with -uall.
    let before = changes(root, None)?;
    let only_untracked = before
        .iter()
        .all(|line| line.starts_with(b"?? ") && !line.ends_with(b"/"));
    if only_untracked
        && crate::link::sync::additions_fit(root, &local.commit, &remote.commit)
            .map_err(|_| anyhow::anyhow!("cannot check incoming paths"))?
    {
        ensure!(
            changes(root, None)? == before,
            "checkout changed during sync"
        );
        authorize()?;
        ensure!(inspect(root)? == *local, "checkout changed during sync");
        output(
            git(root).args([
                "merge",
                "--ff-only",
                "--no-overwrite-ignore",
                "--quiet",
                &remote.commit,
            ]),
            "cannot fast-forward Git branch",
        )?;
    } else {
        ensure!(!before.is_empty(), "local files block fast-forward");
        follow_saved_edits(root, local, remote, authorize)?;
    }
    ensure!(inspect(root)? == *remote, "checkout changed during sync");
    Ok(())
}

pub(super) fn reconcile(
    wire: &mut impl Wire,
    root: &Path,
    local: &Head,
    remote: &Head,
    initiator: bool,
    authorize: impl Fn() -> Result<()>,
) -> Result<()> {
    local.compatible(remote)?;
    if local.commit == remote.commit {
        return Ok(());
    }
    // Only the ahead peer can prove ancestry when the newer commit is
    // unpushed. The receiver independently checks it after importing objects.
    let ahead = ancestor(root, remote, local)?;
    let other_ahead: bool = if initiator {
        wire.send(&ahead)?;
        wire.recv()?
    } else {
        let other = wire.recv()?;
        wire.send(&ahead)?;
        other
    };
    ensure!(ahead != other_ahead, "Git branches diverged");
    authorize()?;
    ensure!(inspect(root)? == *local, "checkout changed during sync");
    if ahead {
        let data = prepare(root, local, remote)?;
        authorize()?;
        ensure!(inspect(root)? == *local, "checkout changed during sync");
        wire.send_bytes(&data)?;
        ensure!(wire.recv::<bool>()?, "peer could not fast-forward");
        Ok(())
    } else {
        let data = wire.recv_bytes(MAX_BUNDLE)?;
        let result = advance(root, local, remote, &data, authorize);
        wire.send(&result.is_ok())?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn run(root: &Path, args: &[&str]) {
        let result = git(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{args:?} {result:?}");
    }

    fn clones() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        let dst = dir.path().join("destination");
        fs::create_dir(&src).unwrap();
        run(&src, &["init", "-q", "-b", "main"]);
        fs::write(src.join("file"), "one").unwrap();
        fs::write(src.join(".gitignore"), "ignored\n").unwrap();
        run(&src, &["add", "."]);
        run(&src, &["commit", "-qm", "initial"]);
        run(
            dir.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "clone",
                "--local",
                "-q",
                "source",
                "destination",
            ],
        );
        run(&dst, &["remote", "remove", "origin"]);
        (dir, src, dst)
    }

    fn pair() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let (dir, src, dst) = clones();
        fs::write(src.join("file"), "two").unwrap();
        run(&src, &["commit", "-am", "next", "-q"]);
        (dir, src, dst)
    }

    #[test]
    fn fast_forward_preserves_unrelated_untracked_files() {
        let (_dir, src, dst) = pair();
        let old = inspect(&dst).unwrap();
        let new = inspect(&src).unwrap();
        let data = prepare(&src, &new, &old).unwrap();
        fs::write(dst.join("notes"), "unsent").unwrap();
        assert!(!pristine(&dst).unwrap());
        advance(&dst, &old, &new, &data, || Ok(())).unwrap();
        assert_eq!(inspect(&dst).unwrap(), new);
        assert_eq!(fs::read_to_string(dst.join("file")).unwrap(), "two");
        assert_eq!(fs::read_to_string(dst.join("notes")).unwrap(), "unsent");
        assert_eq!(changes(&dst, None).unwrap(), [b"?? notes"]);
        assert!(!pristine(&dst).unwrap());
    }

    #[test]
    fn fast_forward_blocks_an_untracked_collision_and_accepts_only_an_exact_copy() {
        use std::os::unix::fs::MetadataExt;
        let (_dir, src, dst) = clones();
        fs::write(src.join("new"), "incoming").unwrap();
        run(&src, &["add", "new"]);
        run(&src, &["commit", "-qm", "new file only"]);
        let old = inspect(&dst).unwrap();
        let new = inspect(&src).unwrap();
        let data = prepare(&src, &new, &old).unwrap();
        let file = dst.join("new");
        fs::write(&file, "original").unwrap();
        assert!(advance(&dst, &old, &new, &data, || Ok(())).is_err());
        assert_eq!(inspect(&dst).unwrap(), old);
        assert_eq!(fs::read_to_string(&file).unwrap(), "original");
        assert_eq!(changes(&dst, None).unwrap(), [b"?? new"]);

        fs::write(&file, "incoming").unwrap();
        let inode = file.metadata().unwrap().ino();
        advance(&dst, &old, &new, &data, || Ok(())).unwrap();
        assert_eq!(inspect(&dst).unwrap(), new);
        assert_eq!(file.metadata().unwrap().ino(), inode);
        assert!(pristine(&dst).unwrap());
    }

    #[test]
    fn an_untracked_nested_repository_blocks_fast_forward() {
        let (_dir, src, dst) = pair();
        let old = inspect(&dst).unwrap();
        let new = inspect(&src).unwrap();
        let data = prepare(&src, &new, &old).unwrap();
        run(&dst, &["init", "-q", "inner"]);
        assert_eq!(changes(&dst, None).unwrap(), [b"?? inner/"]);
        assert!(advance(&dst, &old, &new, &data, || Ok(())).is_err());
        assert_eq!(inspect(&dst).unwrap(), old);
        assert!(dst.join("inner/.git").is_dir());
    }

    #[test]
    fn an_incremental_bundle_advances_only_the_checked_out_branch() {
        let (_dir, src, dst) = pair();
        let old = inspect(&dst).unwrap();
        let new = inspect(&src).unwrap();
        assert!(ancestor(&src, &old, &new).unwrap());
        assert!(!ancestor(&dst, &new, &old).unwrap());
        let data = prepare(&src, &new, &old).unwrap();
        assert!(advance(&dst, &old, &new, &data, || anyhow::bail!("revoked")).is_err());
        assert_eq!(inspect(&dst).unwrap(), old);
        advance(&dst, &old, &new, &data, || Ok(())).unwrap();
        assert_eq!(inspect(&dst).unwrap(), new);
        assert_eq!(fs::read_to_string(dst.join("file")).unwrap(), "two");
        assert_eq!(
            output(
                git(&dst).args(["for-each-ref", "--format=%(refname)"]),
                "refs"
            )
            .unwrap(),
            b"refs/heads/main\n"
        );
    }

    #[test]
    fn fast_forward_preserves_local_edits_and_ignored_files() {
        let (_dir, src, dst) = pair();
        let old = inspect(&dst).unwrap();
        let new = inspect(&src).unwrap();
        let data = prepare(&src, &new, &old).unwrap();
        fs::write(dst.join("file"), "local").unwrap();
        assert!(advance(&dst, &old, &new, &data, || Ok(())).is_err());
        assert_eq!(fs::read_to_string(dst.join("file")).unwrap(), "local");

        fs::write(dst.join("file"), "one").unwrap();
        fs::write(dst.join("ignored"), "keep").unwrap();
        fs::write(src.join("ignored"), "remote").unwrap();
        run(&src, &["add", "-f", "ignored"]);
        run(&src, &["commit", "-qm", "add ignored path"]);
        let new = inspect(&src).unwrap();
        let data = prepare(&src, &new, &old).unwrap();
        assert!(advance(&dst, &old, &new, &data, || Ok(())).is_err());
        assert_eq!(inspect(&dst).unwrap(), old);
        assert_eq!(fs::read_to_string(dst.join("ignored")).unwrap(), "keep");
    }

    #[test]
    fn peer_committing_identical_saved_edits_never_rewrites_the_files() {
        use std::os::unix::fs::MetadataExt;
        let (_dir, src, dst) = pair();
        for root in [&src, &dst] {
            fs::write(root.join("new"), "same change").unwrap();
        }
        run(&src, &["add", "new"]);
        run(&src, &["commit", "-qm", "add new file"]);
        let old = inspect(&dst).unwrap();
        let new = inspect(&src).unwrap();
        let data = prepare(&src, &new, &old).unwrap();
        fs::write(dst.join("file"), "two").unwrap();
        let file = dst.join("file");
        let inode = file.metadata().unwrap().ino();
        let index = dst.join(".git/index");
        let mode = index.metadata().unwrap().mode();
        advance(&dst, &old, &new, &data, || Ok(())).unwrap();
        assert_eq!(inspect(&dst).unwrap(), new);
        assert_eq!(file.metadata().unwrap().ino(), inode);
        assert_eq!(index.metadata().unwrap().mode(), mode);
        assert!(changes(&dst, None).unwrap().is_empty());
    }

    #[test]
    fn private_server_forks_match_by_full_origin_without_a_provider_login() {
        let (_dir, src, dst) = pair();
        run(
            &src,
            &[
                "remote",
                "add",
                "origin",
                "git@gitlab.example.test:team/app.git",
            ],
        );
        run(
            &dst,
            &[
                "remote",
                "add",
                "origin",
                "https://gitlab.example.test/team/app.git",
            ],
        );
        let expected = inspect(&src).unwrap();
        inspect(&dst).unwrap().compatible(&expected).unwrap();
        run(
            &dst,
            &[
                "remote",
                "set-url",
                "origin",
                "git@gitlab.example.test:other/app.git",
            ],
        );
        assert!(inspect(&dst).unwrap().compatible(&expected).is_err());
        run(
            &dst,
            &[
                "remote",
                "set-url",
                "origin",
                "https://user@gitlab.example.test/team/app.git",
            ],
        );
        assert!(inspect(&dst).is_err());
    }

    #[test]
    fn staged_contents_and_busy_locks_are_preserved() {
        let (_dir, src, dst) = pair();
        let old = inspect(&dst).unwrap();
        let new = inspect(&src).unwrap();
        let data = prepare(&src, &new, &old).unwrap();
        fs::write(dst.join("file"), "two").unwrap();
        let lock = dst.join(".git/index.lock");
        fs::write(&lock, "in progress").unwrap();
        assert!(inspect(&dst).is_err());
        assert!(advance(&dst, &old, &new, &data, || Ok(())).is_err());
        assert_eq!(fs::read_to_string(&lock).unwrap(), "in progress");
        fs::remove_file(lock).unwrap();

        let index = dst.join(".git/index");
        let before = fs::read(&index).unwrap();
        let branch_lock = dst.join(".git/refs/heads/main.lock");
        fs::write(&branch_lock, "busy").unwrap();
        assert!(advance(&dst, &old, &new, &data, || Ok(())).is_err());
        assert_eq!(fs::read(&index).unwrap(), before);
        fs::remove_file(branch_lock).unwrap();

        run(&dst, &["add", "file"]);
        let before = fs::read(&index).unwrap();
        assert!(advance(&dst, &old, &new, &data, || Ok(())).is_err());
        assert_eq!(fs::read(&index).unwrap(), before);
        assert_eq!(inspect(&dst).unwrap(), old);
        assert_eq!(fs::read_to_string(dst.join("file")).unwrap(), "two");
    }

    #[test]
    fn a_save_during_the_final_check_preserves_both_the_edit_and_previous_index() {
        let (_dir, src, dst) = pair();
        let old = inspect(&dst).unwrap();
        let new = inspect(&src).unwrap();
        let data = prepare(&src, &new, &old).unwrap();
        let index = dst.join(".git/index");
        let before = fs::read(&index).unwrap();
        let file = dst.join("file");
        fs::write(&file, "two").unwrap();
        let race = || {
            if dst.join(".git/index.lock").is_file() {
                fs::write(&file, "third")?;
            }
            Ok(())
        };
        assert!(advance(&dst, &old, &new, &data, race).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "third");
        assert_eq!(fs::read(index).unwrap(), before);
        assert_eq!(inspect(&dst).unwrap(), old);
    }

    #[test]
    fn reject_changed_branch_origin_and_untrusted_object_ids() {
        let (_dir, src, dst) = pair();
        let new = inspect(&src).unwrap();
        let old = inspect(&dst).unwrap();
        let mut other = new.clone();
        other.commit = "--help".into();
        assert!(old.compatible(&other).is_err());
        run(
            &dst,
            &["remote", "add", "origin", "git@github.com:other/fork.git"],
        );
        assert!(inspect(&dst).unwrap().compatible(&new).is_err());
        run(&dst, &["remote", "remove", "origin"]);
        run(&dst, &["switch", "-qc", "another"]);
        assert!(inspect(&dst).unwrap().compatible(&new).is_err());
        let data = prepare(&src, &new, &old).unwrap();
        assert!(advance(&dst, &old, &new, &data, || Ok(())).is_err());
        assert_eq!(inspect(&dst).unwrap().commit, old.commit);
        run(&dst, &["switch", "-q", "--detach"]);
        assert!(inspect(&dst).is_err());
    }
}
