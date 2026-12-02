//! Whether a worktree is in the middle of a git operation, and backing out
//! of one.

use std::fmt;
use std::path::{Path, PathBuf};

use super::super::cli::{self, GitError};

/// An operation git leaves a worktree in the middle of when it stops for
/// the user: on a conflict, or between the steps of a sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitOperation {
    Rebase,
    /// `git am`, applying a mailbox of patches.
    Am,
    CherryPick,
    Revert,
    Merge,
}

impl GitOperation {
    /// The git command that started it, and that ends it with `--abort`.
    pub fn command(self) -> &'static str {
        match self {
            GitOperation::Rebase => "rebase",
            GitOperation::Am => "am",
            GitOperation::CherryPick => "cherry-pick",
            GitOperation::Revert => "revert",
            GitOperation::Merge => "merge",
        }
    }

    /// Whether `HEAD` stays on the branch while the operation runs, so
    /// that the branch can be reset in the middle of one. A rebase detaches
    /// `HEAD` and only its `--abort` puts the branch back; `git am` keeps
    /// its patches somewhere a reset does not look.
    pub(super) fn keeps_head_on_branch(self) -> bool {
        match self {
            GitOperation::CherryPick | GitOperation::Revert | GitOperation::Merge => true,
            GitOperation::Rebase | GitOperation::Am => false,
        }
    }

    pub(super) fn abort_args(self) -> [&'static str; 2] {
        [self.command(), "--abort"]
    }

    /// Forgets the operation and touches neither `HEAD`, the index nor the
    /// files.
    pub(super) fn quit_args(self) -> [&'static str; 2] {
        [self.command(), "--quit"]
    }
}

impl fmt::Display for GitOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.command())
    }
}

/// The operation `worktree` is in the middle of, if any, read the way `git
/// status` reads it. Changes nothing.
///
/// A rebase is looked for first: one that stopped on a conflict has left a
/// cherry-pick's marks as well, and it is the rebase that has to be ended.
/// A cherry-pick or revert of several commits counts for as long as commits
/// of it are still to come, also between two of them, when no pick is
/// stopped.
pub fn operation_in_progress(worktree: &Path) -> Result<Option<GitOperation>, GitError> {
    // The worktree's own git directory: a linked worktree keeps the state
    // of its operations there, apart from the clone's.
    let git_dir = cli::run(worktree, &["rev-parse", "--absolute-git-dir"])?;
    let git_dir = PathBuf::from(git_dir.trim());

    if git_dir.join("rebase-merge").is_dir() {
        return Ok(Some(GitOperation::Rebase));
    }
    let apply = git_dir.join("rebase-apply");
    if apply.is_dir() {
        return Ok(Some(if apply.join("applying").exists() {
            GitOperation::Am
        } else {
            GitOperation::Rebase
        }));
    }
    // These three are asked of git, not looked for as files: where a ref
    // lives is the ref storage's business.
    if has_ref(worktree, "CHERRY_PICK_HEAD")? {
        return Ok(Some(GitOperation::CherryPick));
    }
    if has_ref(worktree, "REVERT_HEAD")? {
        return Ok(Some(GitOperation::Revert));
    }
    if let Some(operation) = sequence_to_come(&git_dir) {
        return Ok(Some(operation));
    }
    if has_ref(worktree, "MERGE_HEAD")? {
        return Ok(Some(GitOperation::Merge));
    }
    Ok(None)
}

/// End `operation` in `worktree` with its `--abort`, which puts the
/// worktree back where the operation started. Git refuses when that would
/// overwrite changes made since; the error is git's.
pub fn abort_operation(worktree: &Path, operation: GitOperation) -> Result<(), GitError> {
    cli::run(worktree, &operation.abort_args())?;
    Ok(())
}

fn has_ref(worktree: &Path, name: &str) -> Result<bool, GitError> {
    let output = cli::run_output(worktree, &["rev-parse", "--verify", "--quiet", name])?;
    match output.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(GitError::CommandFailed(output.stderr)),
    }
}

/// What the commits still to come of a cherry-pick or revert sequence are
/// for, from the first instruction of its todo list.
fn sequence_to_come(git_dir: &Path) -> Option<GitOperation> {
    let todo = std::fs::read_to_string(git_dir.join("sequencer").join("todo")).ok()?;
    let instruction = todo
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?;
    match instruction.split_whitespace().next()? {
        "pick" | "p" => Some(GitOperation::CherryPick),
        "revert" => Some(GitOperation::Revert),
        _ => None,
    }
}
