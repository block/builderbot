//! Recording what is in a worktree right now, committed or not, without
//! changing any of it: the index, the tracked files as they are on disk,
//! and the untracked files, as trees, and from those a commit that a ref
//! can hold.
//!
//! It is what a restore does before the first thing that changes the
//! worktree (see [`restore_worktree_to_snapshot`]), so that nothing it
//! resets, aborts away or deletes is only on disk when it goes.
//!
//! `git stash create` is not enough for that. It refuses an index with
//! unmerged files, which is what a pick that stopped on a conflict leaves,
//! and it has no way to take untracked files. The trees here are written
//! through index files of their own, in a temporary directory, so the
//! worktree's index is never written and never has to be unlocked.
//!
//! [`restore_worktree_to_snapshot`]: super::restore_worktree_to_snapshot

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use super::super::cli::{self, GitError};
use super::kept::{keep_changes, list_kept_changes, KeptChanges};
use super::restore::head_commit;
use super::snapshot::{list_uncommitted_paths, resolve_commit};

/// How many paths one git command is given, to stay inside what a command
/// line can carry.
const PATH_BATCH: usize = 200;

/// The author of the commits written here. They are Staged's own records
/// and are never pushed, and a clone with no identity configured must not
/// stop one from being written.
const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "Staged"),
    ("GIT_AUTHOR_EMAIL", "staged@localhost"),
    ("GIT_COMMITTER_NAME", "Staged"),
    ("GIT_COMMITTER_EMAIL", "staged@localhost"),
];

/// A worktree's state as [`capture`] read it. The trees are in the clone's
/// object store; nothing names them until [`Captured::commit`] is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Captured {
    /// The commit `HEAD` was at.
    pub(super) head: String,
    /// The index as a tree. An unmerged file, which a tree has no place
    /// for, is in it as the file is on disk.
    pub(super) index_tree: String,
    /// The tracked files as they are on disk, as a tree.
    pub(super) files_tree: String,
    /// The untracked files that were captured, sorted: the ones git does
    /// not ignore, that are not in the list the caller passed, and that
    /// were still there when they were read.
    pub(super) untracked: Vec<String>,
    /// Their tree, when there are any.
    untracked_tree: Option<String>,
    /// The files left unmerged, sorted.
    pub(super) conflicted: Vec<String>,
    /// Untracked repositories nested in this one, which are not in the
    /// list the caller passed, sorted. No tree can hold one, so they are
    /// not captured, and whoever captured must leave them where they are.
    pub(super) nested_repositories: Vec<String>,
}

/// Read the state of `worktree`. Changes nothing in it: `git status`
/// refreshes the index, as it always does, and the trees are written
/// through copies.
///
/// `known_untracked` are untracked files that are left out: for a restore,
/// the ones that were there when its snapshot was taken, which it leaves
/// on disk. `None` leaves every untracked file out, for a caller that
/// cannot tell which ones it would remove.
pub(super) fn capture(
    worktree: &Path,
    known_untracked: Option<&[String]>,
) -> Result<Captured, GitError> {
    let top = cli::run(worktree, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(top.trim());
    let head = head_commit(&top)?;
    let now = list_uncommitted_paths(&top)?;

    let scratch = tempfile::tempdir()
        .map_err(|e| GitError::CommandFailed(format!("cannot make a scratch directory: {e}")))?;
    let index = scratch.path().join("index");
    copy_index(&top, &head, &index)?;
    let index_file = index.to_string_lossy().into_owned();
    let with_index = [("GIT_INDEX_FILE", index_file.as_str())];

    // The index first. A tree cannot hold an unmerged entry, so those are
    // settled as the files are, deletions included.
    for paths in now.conflicted.chunks(PATH_BATCH) {
        let mut args = vec!["--literal-pathspecs", "add", "-u", "--"];
        args.extend(paths.iter().map(String::as_str));
        cli::run_with_vars(&top, &args, &with_index)?;
    }
    let index_tree = write_tree(&top, &with_index)?;
    // Then every tracked file as it is on disk.
    cli::run_with_vars(&top, &["add", "-u"], &with_index)?;
    let files_tree = write_tree(&top, &with_index)?;

    let (untracked, nested_repositories) = match known_untracked {
        None => (Vec::new(), Vec::new()),
        Some(known) => {
            let known: BTreeSet<&str> = known.iter().map(String::as_str).collect();
            now.untracked
                .iter()
                .filter(|path| !known.contains(path.as_str()))
                .cloned()
                // A trailing slash is how git lists a repository nested in
                // this one: as the one directory, whatever is in it.
                .partition(|path| !path.ends_with('/'))
        }
    };
    #[cfg(test)]
    seams::after_the_listing();
    let (untracked, untracked_tree) = if untracked.is_empty() {
        (untracked, None)
    } else {
        // An index of their own, which starts empty.
        let index = scratch.path().join("untracked-index");
        let index_file = index.to_string_lossy().into_owned();
        let with_index = [("GIT_INDEX_FILE", index_file.as_str())];
        add_untracked(&top, &untracked, &with_index)?;
        // What the tree holds, which is what was there to add: a file can
        // go between the listing and the add.
        let held = cli::run_with_vars(&top, &["ls-files", "-z"], &with_index)?;
        let held: Vec<String> = held
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .collect();
        if held.is_empty() {
            (held, None)
        } else {
            let tree = write_tree(&top, &with_index)?;
            (held, Some(tree))
        }
    };

    Ok(Captured {
        head,
        index_tree,
        files_tree,
        untracked,
        untracked_tree,
        conflicted: now.conflicted,
        nested_repositories,
    })
}

/// Add `untracked`, files `git status` has just listed as untracked, to
/// the index `with_index` names.
///
/// A file that has gone since the listing is passed over: a test run that
/// outlives the agent that started it deletes its temporary files a moment
/// after a Stop, which is just when a restore captures, and a file that is
/// not there has nothing to keep. A file that is there and cannot be read
/// is an error, as is anything else that keeps one out of the tree: what
/// cannot be captured must not be removed, so the caller stops there.
///
/// `git add` cannot do this. It fails on a path that matches no file
/// (`pathspec ... did not match any files`) and has no way to be told to
/// pass one over outside a dry run. `git update-index --add --remove`
/// takes each argument as a path, not a pattern, adds the ones that are
/// files, and with `--remove` takes one that is missing as a removal from
/// the index, which in an index that never had it does nothing.
fn add_untracked(
    top: &Path,
    untracked: &[String],
    with_index: &[(&str, &str)],
) -> Result<(), GitError> {
    for paths in untracked.chunks(PATH_BATCH) {
        let mut args = vec!["update-index", "--add", "--remove", "--"];
        args.extend(paths.iter().map(String::as_str));
        cli::run_with_vars(top, &args, with_index)?;
    }
    Ok(())
}

/// What a test reaches into [`capture`] with.
#[cfg(test)]
pub(super) mod seams {
    use std::cell::RefCell;

    thread_local! {
        static AFTER_THE_LISTING: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// Run `then` in the next capture on this thread, between its listing
    /// of the untracked files and its adding them to a tree: where a
    /// process that outlived its agent deletes a file.
    pub(in super::super) fn after_the_next_listing(then: impl FnOnce() + 'static) {
        AFTER_THE_LISTING.with(|slot| *slot.borrow_mut() = Some(Box::new(then)));
    }

    pub(super) fn after_the_listing() {
        let then = AFTER_THE_LISTING.with(|slot| slot.borrow_mut().take());
        if let Some(then) = then {
            then();
        }
    }
}

impl Captured {
    /// Write the state as one commit, shaped as `git stash push
    /// --include-untracked` shapes one, and return it. Nothing names it
    /// until it is kept.
    ///
    /// Its tree is the tracked files, its first parent `HEAD`, its second
    /// a commit of the index, and its third, when untracked files were
    /// captured, a commit of those with no parent. `git stash apply
    /// <commit>` reads that shape, and the first parent keeps the commits
    /// `HEAD` was on reachable with it.
    fn commit(&self, worktree: &Path, message: &str) -> Result<String, GitError> {
        let index = commit_tree(
            worktree,
            &self.index_tree,
            &[&self.head],
            &format!("index of: {message}"),
        )?;
        let untracked = match &self.untracked_tree {
            Some(tree) => Some(commit_tree(
                worktree,
                tree,
                &[],
                &format!("untracked files of: {message}"),
            )?),
            None => None,
        };
        let mut parents = vec![self.head.as_str(), index.as_str()];
        parents.extend(untracked.as_deref());
        commit_tree(worktree, &self.files_tree, &parents, message)
    }

    /// Keep the state under the session's kept refs ([`keep_changes`]):
    /// in the commit an earlier call kept, when this very state is what
    /// that one holds, and in a new one otherwise. The flag says it was
    /// the earlier one, so a restore that is tried again over a worktree
    /// nothing has touched keeps one commit and not one per try.
    pub(super) fn keep(
        &self,
        worktree: &Path,
        session_id: &str,
        message: &str,
    ) -> Result<(KeptChanges, bool), GitError> {
        for commit in list_kept_changes(worktree, session_id)? {
            if self.is_held_by(worktree, &commit)? {
                return Ok((keep_changes(worktree, session_id, &commit)?, true));
            }
        }
        let commit = self.commit(worktree, message)?;
        Ok((keep_changes(worktree, session_id, &commit)?, false))
    }

    /// Whether `commit`, one [`Self::commit`] wrote, holds this very
    /// state: the same `HEAD`, index, files and untracked files.
    fn is_held_by(&self, worktree: &Path, commit: &str) -> Result<bool, GitError> {
        let tree_of = |revision: String| -> Result<Option<String>, GitError> {
            let tree = format!("{revision}^{{tree}}");
            let output = cli::run_output(worktree, &["rev-parse", "--verify", "--quiet", &tree])?;
            match output.code {
                Some(0) => Ok(Some(output.stdout.trim().to_string())),
                Some(1) => Ok(None),
                _ => Err(GitError::CommandFailed(output.stderr)),
            }
        };
        Ok(
            resolve_commit(worktree, &format!("{commit}^1"))?.as_deref() == Some(&self.head)
                && tree_of(commit.to_string())?.as_deref() == Some(&self.files_tree)
                && tree_of(format!("{commit}^2"))?.as_deref() == Some(&self.index_tree)
                && tree_of(format!("{commit}^3"))? == self.untracked_tree,
        )
    }

    /// The captured untracked files that `tree` does not have with the
    /// same content.
    pub(super) fn untracked_not_as_in(
        &self,
        worktree: &Path,
        tree: &str,
    ) -> Result<BTreeSet<String>, GitError> {
        let Some(untracked) = &self.untracked_tree else {
            return Ok(BTreeSet::new());
        };
        // Without the deletions, which are every other file of `tree`.
        let output = cli::run(
            worktree,
            &[
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                "--diff-filter=d",
                tree,
                untracked,
                "--",
            ],
        )?;
        Ok(output
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// The tracked files that were on disk, which are the files of the
    /// tree [`Self::commit`] gives its commit, named from the top of the
    /// worktree.
    pub(super) fn tracked_files(&self, worktree: &Path) -> Result<HashSet<String>, GitError> {
        let listed = cli::run(
            worktree,
            &[
                "ls-tree",
                "-r",
                "-z",
                "--name-only",
                "--full-tree",
                &self.files_tree,
            ],
        )?;
        Ok(listed
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// The paths with an uncommitted change, sorted: where the index or
    /// the file differs from `HEAD`, the unmerged files, and the untracked
    /// files that were captured.
    fn uncommitted_paths(&self, worktree: &Path) -> Result<Vec<String>, GitError> {
        let mut paths: BTreeSet<String> = differing_paths(worktree, &self.head, &self.index_tree)?;
        paths.extend(differing_paths(worktree, &self.head, &self.files_tree)?);
        paths.extend(self.conflicted.iter().cloned());
        paths.extend(self.untracked.iter().cloned());
        Ok(paths.into_iter().collect())
    }
}

/// The paths at which two trees (or commits) differ. A rename is both of
/// its paths.
pub(super) fn differing_paths(
    worktree: &Path,
    a: &str,
    b: &str,
) -> Result<BTreeSet<String>, GitError> {
    if a == b {
        return Ok(BTreeSet::new());
    }
    let output = cli::run(
        worktree,
        &["diff", "--name-only", "-z", "--no-renames", a, b, "--"],
    )?;
    Ok(output
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// Copy the index of the worktree at `top` to `to`, for git to write
/// trees through without touching the original.
///
/// The copy keeps the original's modification time. Git takes a file
/// whose time is not older than its index for one that may have changed
/// without the index seeing it, and reads it again; against a copy with a
/// newer time, an edit made in the same second as the last `git` command
/// would pass for unchanged and be left out of the trees.
fn copy_index(top: &Path, head: &str, to: &Path) -> Result<(), GitError> {
    let git_dir = cli::run(top, &["rev-parse", "--absolute-git-dir"])?;
    let index = PathBuf::from(git_dir.trim()).join("index");
    let failed =
        |e: std::io::Error| GitError::CommandFailed(format!("cannot copy the index to read: {e}"));
    let modified = match std::fs::metadata(&index) {
        Ok(metadata) => metadata.modified().map_err(failed)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A worktree that has no index yet has nothing staged: its
            // index is `HEAD`.
            let to = to.to_string_lossy().into_owned();
            cli::run_with_vars(top, &["read-tree", head], &[("GIT_INDEX_FILE", &to)])?;
            return Ok(());
        }
        Err(e) => return Err(failed(e)),
    };
    std::fs::copy(&index, to).map_err(failed)?;
    std::fs::File::options()
        .write(true)
        .open(to)
        .and_then(|copy| copy.set_modified(modified))
        .map_err(failed)
}

fn write_tree(top: &Path, with_index: &[(&str, &str)]) -> Result<String, GitError> {
    let tree = cli::run_with_vars(top, &["write-tree"], with_index)?;
    Ok(tree.trim().to_string())
}

fn commit_tree(
    worktree: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
) -> Result<String, GitError> {
    // Never signed: a signing prompt has nobody to answer it, and
    // `git stash create` does not sign what it writes either.
    let mut args = vec!["commit-tree", "--no-gpg-sign", tree, "-m", message];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    let commit = cli::run_with_vars(worktree, &args, &IDENTITY)?;
    Ok(commit.trim().to_string())
}

/// What [`keep_uncommitted_state`] kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptState {
    /// The commit that holds the state, shaped as a stash is, and its
    /// ref. The tracked files are in its tree and the untracked ones in
    /// its third parent's.
    pub kept: KeptChanges,
    /// The paths that had an uncommitted change, sorted, untracked files
    /// among them.
    pub paths: Vec<String>,
    /// Untracked repositories nested in the worktree, which the commit
    /// does not hold.
    pub nested_repositories: Vec<String>,
    /// Whether this very state was kept for the session before, by an
    /// earlier call: nothing new was written.
    pub already_kept: bool,
}

/// Keep everything uncommitted in `worktree`, untracked files included,
/// in a commit under the session's kept refs ([`keep_changes`]), for a
/// worktree that is about to be removed. The worktree is left exactly as
/// it is. `None` when it has nothing uncommitted.
///
/// A second call over the same state finds the commit the first one kept
/// ([`KeptState::already_kept`]).
pub fn keep_uncommitted_state(
    worktree: &Path,
    session_id: &str,
) -> Result<Option<KeptState>, GitError> {
    let captured = capture(worktree, Some(&[]))?;
    let paths = captured.uncommitted_paths(worktree)?;
    if paths.is_empty() && captured.nested_repositories.is_empty() {
        return Ok(None);
    }
    let message =
        format!("Staged: uncommitted files kept from the private worktree of session {session_id}");
    let (kept, already_kept) = captured.keep(worktree, session_id, &message)?;
    Ok(Some(KeptState {
        kept,
        paths,
        nested_repositories: captured.nested_repositories,
        already_kept,
    }))
}
