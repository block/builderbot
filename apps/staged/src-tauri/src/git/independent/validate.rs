//! Checking a worktree after an integration turn: is it what a turn that
//! landed its commits leaves, with everything else as the snapshot found
//! it?

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use super::super::cli::{self, GitError};
use super::super::refs::is_ancestor;
use super::operation::{operation_in_progress, GitOperation};
use super::restore::{checked_out_branch, head_commit};
use super::snapshot::{
    integration_snapshot_namespace, list_uncommitted_paths, pinned_integration_snapshot,
    WorktreeSnapshot,
};

/// What [`validate_integrated_worktree`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegratedWorktree {
    /// The branch has new commits on top of the snapshot's tip and nothing
    /// else differs from the snapshot. `head` is where the branch is.
    Landed { head: String },
    /// The worktree is not one to record an integration from. It is owed a
    /// restore.
    Invalid(IntegrationInvalid),
}

/// Why a worktree is not what a finished integration turn should leave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrationInvalid {
    /// A cherry-pick, revert, merge or rebase was left unfinished.
    OperationInProgress(GitOperation),
    /// The worktree no longer has the branch checked out: `HEAD` is on
    /// `checked_out`, or detached when that is `None`.
    NotOnBranch { checked_out: Option<String> },
    /// `HEAD` is still at the snapshot's tip: nothing landed.
    NoCommit,
    /// The branch no longer descends from the snapshot's tip.
    DoesNotDescendFromTip { head: String },
    /// Files were left unmerged.
    Conflicted(Vec<String>),
    /// Tracked files whose uncommitted change is not the one the snapshot
    /// holds: changed further, staged differently, reverted, or changed
    /// where there was no uncommitted change before.
    UncommittedChanged(Vec<String>),
    /// Untracked files that were not there when the snapshot was taken.
    NewUntracked(Vec<String>),
}

impl fmt::Display for IntegrationInvalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OperationInProgress(operation) => {
                write!(f, "a {operation} was left in progress")
            }
            Self::NotOnBranch {
                checked_out: Some(other),
            } => write!(f, "the branch worktree was switched to {other}"),
            Self::NotOnBranch { checked_out: None } => {
                write!(f, "the branch worktree was left on a detached HEAD")
            }
            Self::NoCommit => write!(f, "no commit on the branch"),
            Self::DoesNotDescendFromTip { head } => write!(
                f,
                "the branch was moved to {head}, which does not contain the commit it was at"
            ),
            Self::Conflicted(paths) => {
                write!(f, "files were left unmerged: {}", list(paths))
            }
            Self::UncommittedChanged(paths) => write!(
                f,
                "uncommitted changes are not as they were before the integration: {}",
                list(paths)
            ),
            Self::NewUntracked(paths) => {
                write!(f, "untracked files were left behind: {}", list(paths))
            }
        }
    }
}

/// How many paths a message names before it counts the rest.
const NAMED_PATHS: usize = 10;

fn list(paths: &[String]) -> String {
    let named = paths
        .iter()
        .take(NAMED_PATHS)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match paths.len().saturating_sub(NAMED_PATHS) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

/// How many paths one `git diff` is asked about, to stay inside what a
/// command line can carry.
const DIFF_BATCH: usize = 200;

/// Check `worktree` after an integration turn against the snapshot taken
/// before it. Reads only, apart from the index refresh `git status` does.
///
/// A worktree has [`Landed`](IntegratedWorktree::Landed) when all of these
/// hold:
///
/// - no cherry-pick, revert, merge or rebase is in progress;
/// - `branch` is still checked out;
/// - `HEAD` descends from the snapshot's tip and is not the tip;
/// - no file is unmerged;
/// - the tracked files with uncommitted changes are the ones the snapshot
///   lists, each with the content and the index entry the pinned snapshot
///   holds for it;
/// - no untracked file is there that the snapshot does not list. One of
///   the list that is gone is fine: no snapshot holds those.
///
/// It says nothing about whether the commits are right. An error means
/// the question could not be answered, which the caller should treat as a
/// worktree owed a restore; that includes a session with no snapshot
/// pinned.
pub fn validate_integrated_worktree(
    worktree: &Path,
    branch: &str,
    session_id: &str,
    snapshot: &WorktreeSnapshot,
) -> Result<IntegratedWorktree, GitError> {
    let invalid = |why| Ok(IntegratedWorktree::Invalid(why));
    let Some(pinned) = pinned_integration_snapshot(worktree, session_id)? else {
        return Err(GitError::CommandFailed(format!(
            "no snapshot is pinned under {}",
            integration_snapshot_namespace(session_id)?
        )));
    };
    if pinned.tip != snapshot.tip {
        return Err(GitError::CommandFailed(format!(
            "the pinned snapshot was taken at {}, not at {}",
            pinned.tip, snapshot.tip
        )));
    }

    if let Some(operation) = operation_in_progress(worktree)? {
        return invalid(IntegrationInvalid::OperationInProgress(operation));
    }
    let checked_out = checked_out_branch(worktree)?;
    if checked_out.as_deref() != Some(branch) {
        return invalid(IntegrationInvalid::NotOnBranch { checked_out });
    }
    let head = head_commit(worktree)?;
    if head == pinned.tip {
        return invalid(IntegrationInvalid::NoCommit);
    }
    if !is_ancestor(worktree, &pinned.tip, &head)? {
        return invalid(IntegrationInvalid::DoesNotDescendFromTip { head });
    }

    let now = list_uncommitted_paths(worktree)?;
    if !now.conflicted.is_empty() {
        return invalid(IntegrationInvalid::Conflicted(now.conflicted));
    }
    let untracked_before: HashSet<&str> = snapshot
        .untracked_paths
        .iter()
        .map(String::as_str)
        .collect();
    let new_untracked: Vec<String> = now
        .untracked
        .iter()
        .filter(|path| !untracked_before.contains(path.as_str()))
        .cloned()
        .collect();
    if !new_untracked.is_empty() {
        return invalid(IntegrationInvalid::NewUntracked(new_untracked));
    }

    let mut changed = symmetric_difference(&now.tracked, &snapshot.tracked_paths);
    if let Some(changes) = &pinned.changes {
        // What `git stash create` wrote: the commit's own tree is the
        // files as they were, and its second parent's is the index.
        let index = format!("{changes}^2");
        for paths in snapshot.tracked_paths.chunks(DIFF_BATCH) {
            changed.extend(differing(worktree, &["diff"], changes, paths)?);
            changed.extend(differing(worktree, &["diff", "--cached"], &index, paths)?);
        }
    }
    changed.sort();
    changed.dedup();
    if !changed.is_empty() {
        return invalid(IntegrationInvalid::UncommittedChanged(changed));
    }

    Ok(IntegratedWorktree::Landed { head })
}

/// The paths in one sorted list and not in the other.
fn symmetric_difference(a: &[String], b: &[String]) -> Vec<String> {
    let in_a: HashSet<&str> = a.iter().map(String::as_str).collect();
    let in_b: HashSet<&str> = b.iter().map(String::as_str).collect();
    a.iter()
        .filter(|path| !in_b.contains(path.as_str()))
        .chain(b.iter().filter(|path| !in_a.contains(path.as_str())))
        .cloned()
        .collect()
}

/// The ones of `paths` that `diff` (`git diff`, of the files or of the
/// index) finds different from `tree`.
fn differing(
    worktree: &Path,
    diff: &[&str],
    tree: &str,
    paths: &[String],
) -> Result<Vec<String>, GitError> {
    let mut args = vec!["--literal-pathspecs"];
    args.extend(diff);
    args.extend(["--name-only", "--no-renames", "-z", tree, "--"]);
    args.extend(paths.iter().map(String::as_str));
    let output = cli::run(worktree, &args)?;
    Ok(output
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}
