//! Writing a worktree's refreshed index back.
//!
//! The git state builds read with `--no-optional-locks`
//! (`state::NO_OPTIONAL_LOCKS`), so nothing they refresh is kept. A plain
//! `git status` keeps it, and holds `.git/index.lock` while it collects. A
//! rebase that starts in the worktree meanwhile fails on that lock, so this
//! is only for a moment when nothing can be starting there.

use std::path::Path;

use super::cli::{self, GitError};

/// Refresh the index of `worktree` and write it back, with a `git status`
/// that is allowed its lock: the stat information of the tracked files, and
/// the fsmonitor token when `core.fsmonitor` is on. The reads that follow
/// then start from an index that agrees with the files.
///
/// In a worktree that was just checked out there is usually nothing to
/// write, and this costs one status of an index that is already fresh. It
/// earns its keep when the checkout's `post-checkout` hook rewrote tracked
/// files: every read would otherwise hash those files again.
///
/// Untracked files are left out. Looking for them is the slow part of a
/// status, and nothing about them is kept in the index for the scopes the
/// state builds read with.
///
/// This holds `.git/index.lock` for as long as it runs. The caller has to
/// know that no pipeline, session or command of the app can start in
/// `worktree` until it returns. `branches::create_and_link_worktree` is the
/// one caller: it has just made the worktree and has not linked it to its
/// branch.
pub fn refresh_worktree_index(worktree: &Path) -> Result<(), GitError> {
    cli::run(
        worktree,
        &["status", "--porcelain=1", "--untracked-files=no"],
    )
    .map(|_| ())
}
