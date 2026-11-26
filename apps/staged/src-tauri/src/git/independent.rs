//! Git for independent commit sessions: a commit session that implements
//! its change in a private side worktree, detached at the branch's tip, and
//! later lands its commits in the branch's own worktree (the main worktree)
//! when its turn in the branch's queue comes.
//!
//! The helpers here are the git half of that and know nothing of sessions
//! beyond an id to name things by:
//!
//! - **Side worktrees.** [`independent_worktree_path_for`] says where one
//!   lives, [`create_detached_worktree`] makes it,
//!   [`remove_worktree_keeping_branch`] removes it and
//!   [`list_independent_worktrees`] finds the ones on disk.
//! - **Before an integration turn.** [`operation_in_progress`] tells whether
//!   the main worktree is in the middle of something,
//!   [`list_range_changed_paths`] and [`UncommittedPaths::overlapping`]
//!   whether its uncommitted changes are to files the session's commits
//!   touch, and [`snapshot_uncommitted_changes`] records what is there.
//!   [`list_range_commits`] lists the commits to name in the prompt.
//! - **After it.** [`validate_integrated_worktree`] tells whether the main
//!   worktree is what a turn that landed its commits leaves, and
//!   [`restore_worktree_to_snapshot`] puts it back when it is not, or when
//!   the turn did not end well.
//!
//! Everything runs with the worktree's captured shell environment, reads
//! included: each sits next to a command in the same worktree that needs
//! it, for the checkout's filters or the user's hooks.
//!
//! [`independent_worktree_path_for`]: super::independent_worktree_path_for
//! [`create_detached_worktree`]: super::create_detached_worktree
//! [`remove_worktree_keeping_branch`]: super::remove_worktree_keeping_branch

mod capture;
mod kept;
mod landed;
mod operation;
mod range;
mod restore;
#[cfg(test)]
mod restore_tests;
mod snapshot;
#[cfg(test)]
pub(crate) mod tests;
mod validate;
#[cfg(test)]
mod validate_tests;

use std::path::{Path, PathBuf};

use super::cli::GitError;
use super::worktree::{independent_worktree_root_for, is_plain_id_segment};

pub use capture::{keep_uncommitted_state, KeptState};
pub use kept::{
    delete_kept_ref, keep_changes, kept_changes_namespace, list_kept_changes,
    list_kept_commit_files, list_kept_refs, restamp_kept_refs, KeptChanges, KeptFiles, KeptRef,
};
#[cfg(test)]
pub(crate) use kept::{keep_changes_at, restamp_kept_refs_at};
pub use landed::{discard_landing_marks, list_landing_marks, mark_landing, marked_landing};
pub use operation::{abort_operation, operation_in_progress, GitOperation};
pub use range::{list_range_changed_paths, list_range_commits, range_landed_at, RangeCommit};
pub use restore::{
    restore_worktree_to_snapshot, HeadLeftAlone, RestoreFailed, RestoreOutcome, SetAside,
    SinceSnapshot,
};
pub use snapshot::{
    discard_integration_snapshot, discard_integration_snapshot_keeping_changes,
    integration_snapshot_namespace, list_pinned_integration_snapshots, list_uncommitted_paths,
    pinned_integration_snapshot, snapshot_uncommitted_changes, PinnedSnapshot, UncommittedPaths,
    WorktreeSnapshot,
};
pub use validate::{validate_integrated_worktree, IntegratedWorktree, IntegrationInvalid};

/// The git directory the worktrees of `worktree`'s clone share, by absolute
/// path: where every one of them writes its objects and refs, and under
/// which each keeps its own index. A session that commits in a worktree
/// other than the one it runs in writes here.
pub fn shared_git_dir(worktree: &Path) -> Result<PathBuf, GitError> {
    let dir = super::cli::run(
        worktree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(PathBuf::from(dir.trim()))
}

/// A directory under a project's `independent/` folder, named by the
/// session whose side worktree it is, or was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndependentWorktreeDir {
    pub session_id: String,
    pub path: PathBuf,
}

/// The side worktree directories a project has on disk, by session id.
///
/// This reads the directory, not git: a directory is listed whether or not
/// its clone still knows it as a worktree, which is what a sweep for
/// leftovers needs. Whether one should still be there is for the caller to
/// decide from its session row.
pub fn list_independent_worktrees(
    project_id: &str,
) -> Result<Vec<IndependentWorktreeDir>, GitError> {
    list_independent_worktrees_in(&independent_worktree_root_for(project_id)?)
}

/// [`list_independent_worktrees`] for an `independent/` folder given by
/// path. A folder that is not there holds none. An entry that is not a
/// directory, or whose name could not be a session id, is not a side
/// worktree and is left out.
pub fn list_independent_worktrees_in(root: &Path) -> Result<Vec<IndependentWorktreeDir>, GitError> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(GitError::CommandFailed(format!(
                "cannot list {}: {e}",
                root.display()
            )))
        }
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        // Not followed: a symlink is nothing Staged put here.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(session_id) = entry.file_name().into_string() else {
            continue;
        };
        if is_plain_id_segment(&session_id) {
            found.push(IndependentWorktreeDir {
                session_id,
                path: entry.path(),
            });
        }
    }
    found.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    Ok(found)
}

/// The clone `side_worktree` is a worktree of, or `None` when git does not
/// know the directory as the top of one: it is gone, was never finished, or
/// has lost its `.git` file.
///
/// Asked of the directory itself, for a caller that has nothing else to
/// name the clone by, such as a sweep for leftovers. A directory that is
/// only somewhere inside another repository is not that repository's
/// worktree, so the answer is checked against the directory.
pub fn clone_of_side_worktree(side_worktree: &Path) -> Option<PathBuf> {
    if !side_worktree.is_dir() {
        return None;
    }
    let top = super::cli::run(side_worktree, &["rev-parse", "--show-toplevel"]).ok()?;
    let top = std::fs::canonicalize(top.trim()).ok()?;
    if top != std::fs::canonicalize(side_worktree).ok()? {
        return None;
    }
    super::get_repo_root(side_worktree).ok().map(PathBuf::from)
}
