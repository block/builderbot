//! The side worktree of an independent commit session: a detached checkout
//! of the branch's tip, beside the branch's own worktree, that one session
//! implements in (see [`crate::store::IndependentPhase`]).
//!
//! Both operations here take the clone's worktree lock, like every other
//! `git worktree` change Staged makes in a clone. Where the worktree goes
//! is [`git::independent_worktree_path_for`]; when it is made and what runs
//! in it first is the session start's (`session_commands::independent`).

use std::path::{Path, PathBuf};

use super::clone_worktree_lock_for;
use crate::git;

/// An independent commit session's side worktree, as
/// [`create_independent_worktree`] left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndependentWorktree {
    /// The checkout root. The session's working directory is this plus the
    /// repository subpath.
    pub(crate) path: PathBuf,
    /// The commit it was created at: the branch's tip at that moment, and
    /// the start of the range the session later lands.
    pub(crate) base_sha: String,
}

/// Create the side worktree of an independent commit session at
/// `side_worktree`, detached at the commit `main_worktree` (the branch's
/// own worktree) has checked out.
///
/// The tip is read and the worktree added under the clone's worktree lock,
/// like every other `git worktree add` Staged runs in a clone. Uncommitted
/// changes in the branch's worktree are not carried over. `post-checkout`
/// fires from the add (see [`git::create_detached_worktree`]).
///
/// A directory already at the path is one of two things, because the path
/// is named by the session id and this runs only for a session that has
/// nothing there to keep. For a session no agent has worked in yet, it is
/// what an earlier start left when it was cut off. For one that is
/// continued after its commits landed, it is the worktree it landed from,
/// which the run that landed it has not removed yet. Either way it is
/// removed and the worktree made again at the branch's tip as it is now.
/// An add that fails is removed too, so the next start begins from nothing.
pub(crate) fn create_independent_worktree(
    main_worktree: &Path,
    side_worktree: &Path,
) -> Result<IndependentWorktree, String> {
    let clone = PathBuf::from(git::get_repo_root(main_worktree).map_err(|e| e.to_string())?);
    let lock = clone_worktree_lock_for(&clone);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());

    if side_worktree.exists() {
        log::info!(
            "Removing the side worktree an interrupted start left at {}",
            side_worktree.display()
        );
        git::remove_worktree_keeping_branch(&clone, side_worktree)?;
    }

    let base_sha = git::get_head_sha(main_worktree).map_err(|e| e.to_string())?;
    if let Err(e) = git::create_detached_worktree(&clone, &base_sha, side_worktree) {
        if let Err(cleanup) = git::remove_worktree_keeping_branch(&clone, side_worktree) {
            log::warn!(
                "Could not remove the incomplete side worktree at {}: {cleanup}",
                side_worktree.display()
            );
        }
        return Err(format!("Failed to create the session's worktree: {e}"));
    }

    Ok(IndependentWorktree {
        path: side_worktree.to_path_buf(),
        base_sha,
    })
}

/// Remove an independent commit session's side worktree, under the clone's
/// worktree lock. `main_worktree` is the branch's own worktree, which names
/// the clone. A path with nothing at it is fine.
pub(crate) fn remove_independent_worktree(
    main_worktree: &Path,
    side_worktree: &Path,
) -> Result<(), String> {
    let clone = PathBuf::from(git::get_repo_root(main_worktree).map_err(|e| e.to_string())?);
    let lock = clone_worktree_lock_for(&clone);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    git::remove_worktree_keeping_branch(&clone, side_worktree)
}

#[cfg(test)]
mod tests;
