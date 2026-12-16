//! Which repositories' default branches the stack resolver is given as
//! known.
//!
//! The default branch stored on a repository's badge is not always one that
//! was detected. Detection ends on `main` when it cannot ask: a repository
//! first seen offline, or with `gh` signed out, is stored as `main` whatever
//! its default branch is, and nothing asks again once a value is stored. The
//! resolver takes a known default branch as fact: every other base then
//! reads as a branch the project does not have, which is said to the user
//! and to agents as "stacked on".
//!
//! So a stored default branch is only where to look. It is known once a
//! local checkout of the repository agrees with it, by the checkout's
//! `origin/HEAD` (`git::origin_head_branch`): what origin reported as its
//! default branch when the clone was made, which no fallback writes. The
//! checkout is a worktree of one of the project's branches. Every worktree
//! of a clone has the clone's refs, and the branch list has those paths
//! already.
//!
//! Neither value is the default branch on its own, since either can be
//! the one that is wrong:
//!
//! - the stored one can be the fallback, as above;
//! - `origin/HEAD` is written when the clone is made and nothing here
//!   refreshes it. A default branch renamed or changed on GitHub since is
//!   the old one there, while the stored value can be the one origin
//!   reports now (`git remote show origin`, or GitHub).
//!
//! So:
//!
//! - When the two agree, that is the default branch.
//! - When they differ, the default branch is not known. Taking the
//!   checkout's would make the repository's real default branch an outside
//!   parent wherever `origin/HEAD` is stale, and taking the stored one
//!   would do the same wherever it is the fallback.
//! - With no local checkout of the repository in the project (a remote
//!   project, or worktrees that are still being made), or a checkout with
//!   no `origin/HEAD`, the default branch is not known either.
//!
//! While it is not known, no base is reported as an outside parent.
//!
//! The read is one `git rev-parse` per repository, and it is made only when
//! the resolver would use the answer: see [`reads_default_branch`]. A
//! project whose branches are all based on the stored default branch, or on
//! each other, makes none.

use std::collections::HashSet;
use std::path::Path;

use super::inputs::ListedBranch;
use super::{bare, repo_key, DefaultBranches, StackBranch};
use crate::git;
use crate::store;

/// The default branch of each repository in `inputs` whose stored default
/// branch a local checkout agrees with, for the repositories where the
/// resolver would read it.
/// `inputs` starts with one entry per branch of `branches`, in their order.
/// `stored` is the default branches on the repositories' badges.
pub(super) fn confirmed_default_branches(
    inputs: &[StackBranch],
    branches: &[ListedBranch],
    stored: &DefaultBranches,
) -> DefaultBranches {
    let mut confirmed = DefaultBranches::default();
    let mut asked = HashSet::new();
    for (index, input) in inputs.iter().enumerate() {
        let Some(repo) = input.github_repo.as_deref() else {
            continue;
        };
        let Some(stored_default) = stored.get(repo) else {
            continue;
        };
        if asked.contains(&repo_key(repo)) || !reads_default_branch(inputs, index, stored_default) {
            continue;
        }
        asked.insert(repo_key(repo));
        match checkout_default_branch(repo, inputs, branches) {
            Some(default_branch) if default_branch == stored_default => {
                confirmed.insert(repo, &default_branch);
            }
            // One of the two is wrong, and nothing here says which.
            Some(default_branch) => log::debug!(
                "{repo}: a checkout has {default_branch} as the default branch, and \
                 {stored_default} is stored; reporting no outside base"
            ),
            None => log::debug!(
                "{repo}: no local checkout confirms the default branch {stored_default}; \
                 reporting no outside base"
            ),
        }
    }
    confirmed
}

/// Whether the resolver's answer for the branch at `index` depends on its
/// repository's default branch, taking the stored one for it.
///
/// Two answers do. A base that names no branch of the project is an outside
/// parent unless it is the default branch. And a branch whose name on
/// origin is the default branch is no parent to the branches based on it; a
/// branch that is its own base is none whatever the default branch is.
fn reads_default_branch(inputs: &[StackBranch], index: usize, stored_default: &str) -> bool {
    let branch = &inputs[index];
    let repo = branch.github_repo.as_deref().map(repo_key);
    let others_in_repo = || {
        inputs
            .iter()
            .enumerate()
            .filter(|&(other_index, other)| {
                other_index != index && other.github_repo.as_deref().map(repo_key) == repo
            })
            .map(|(_, other)| other)
    };

    let base = bare(&branch.base_branch);
    let base_outside_project = !base.is_empty()
        && base != stored_default
        && !branch.is_own_base()
        && !others_in_repo().any(|other| !other.fork_headed && other.origin_name == base);
    let default_branch_with_children = !branch.fork_headed
        && !branch.is_own_base()
        && branch.origin_name == stored_default
        && others_in_repo().any(|other| bare(&other.base_branch) == branch.origin_name);
    base_outside_project || default_branch_with_children
}

/// The default branch `github_repo` has in a local checkout of it: the
/// worktree of the first of the project's branches in that repository that
/// has one on disk.
fn checkout_default_branch(
    github_repo: &str,
    inputs: &[StackBranch],
    branches: &[ListedBranch],
) -> Option<String> {
    let repo = repo_key(github_repo);
    let worktree = inputs
        .iter()
        .zip(branches)
        .filter(|(input, _)| input.github_repo.as_deref().map(repo_key).as_deref() == Some(&repo))
        // A remote branch's worktree is in its workspace, not on this disk.
        .filter(|(_, (branch, _))| branch.branch_type != store::BranchType::Remote)
        .filter_map(|(_, (_, worktree))| worktree.as_deref())
        .map(Path::new)
        .find(|worktree| worktree.exists())?;
    git::origin_head_branch(worktree)
}

#[cfg(test)]
mod tests;
