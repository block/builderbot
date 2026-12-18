//! The paragraph a review prompt gains when the branch's diff carries
//! commits that are a stack parent's.
//!
//! A review reads `merge-base(origin/<base>, HEAD)..HEAD`. For a branch
//! whose parent was squash-merged and which was retargeted onto the
//! parent's base, or whose parent was rewritten under it, that range holds
//! the parent's commits as well as the branch's own (see
//! `git::StackGitState`). The range is left as it is: until the branch is
//! restacked those commits are what its pull request shows. The reviewer is
//! told which they are and to leave them out.
//!
//! The flags are read when the review starts, from the checkout the review
//! runs in, with the build the branch card shows them from. A branch that is
//! stacked on nothing, in a repository with no merged pull request in the
//! project, costs no git call.

use std::path::Path;
use std::sync::Arc;

use super::BranchSessionType;
use crate::git;
use crate::stack::git_flag_inputs::branch_stack_flags_inputs;
use crate::store::{self, Store};

/// The note for a session that is about to start on `branch`: `None` for
/// anything but a review. The git reads run on the blocking pool.
pub(super) async fn at_session_start(
    store: &Arc<Store>,
    branch: &store::Branch,
    worktree: &Path,
    session_type: &BranchSessionType,
) -> Option<String> {
    if !matches!(session_type, BranchSessionType::Review) {
        return None;
    }
    let store = Arc::clone(store);
    let branch = branch.clone();
    let worktree = worktree.to_path_buf();
    tauri::async_runtime::spawn_blocking(move || {
        branch_review_stack_note(&store, &branch, &worktree)
    })
    .await
    .unwrap_or_else(|e| {
        log::warn!("Failed to read the stack flags for a review: {e}");
        None
    })
}

/// What a review is told about the parent's commits in its diff. `None`
/// when the branch carries none, which is every branch that is not stacked
/// and every stack that is in order: a parent that only gained commits adds
/// nothing to the branch's diff.
fn review_stack_note(stack: &git::StackGitState, base_branch: &str) -> Option<String> {
    if !stack.carries_parent_commits() {
        return None;
    }
    let commits = stack.parent_commits.as_ref()?;
    let base_ref = git::origin_ref_for_branch(base_branch);
    let tip = &commits.tip_sha;
    let count = match commits.count {
        1 => "1 commit".to_string(),
        n => format!("{n} commits"),
    };
    let whose = match (commits.merged_pr_number, &commits.merged_branch_name) {
        (Some(number), Some(name)) => format!(
            "from `{name}`, a branch this one was stacked on that has since been merged as \
             PR #{number}"
        ),
        (Some(number), None) => format!(
            "from a branch this one was stacked on that has since been merged as PR #{number}"
        ),
        (None, _) => format!(
            "from an earlier version of `{base_ref}`, the branch this one is stacked on, which \
             was rewritten after this branch was started"
        ),
    };
    let range = super::shell_quote_arg(&format!("{base_ref}..{tip}"));
    Some(format!(
        "This branch has not been restacked, so that diff also includes {count} {whose}. They \
         are the commits up to `{tip}`: list them with `git log --oneline {range}`. They are \
         not this branch's work. Do not comment on changes that only those commits make; this \
         branch's own changes are `git diff {tip}..HEAD`."
    ))
}

/// [`review_stack_note`] for `branch` as its checkout is now. Blocking: it
/// runs git in the worktree, or one exec in the branch's workspace.
///
/// A failed read gives no note, and the review starts without one.
fn branch_review_stack_note(
    store: &Arc<Store>,
    branch: &store::Branch,
    worktree: &Path,
) -> Option<String> {
    let inputs = branch_stack_flags_inputs(store, branch);
    if !inputs.query().asks_git() {
        return None;
    }
    let state = match branch.workspace_name.as_deref() {
        Some(workspace_name) => remote_state(store, branch, workspace_name, inputs.query())?,
        None => {
            let remote_branch =
                git::upstream_branch_name(worktree, &branch.branch_name, &branch.base_branch);
            git::compute_local_branch_git_state_with(
                worktree,
                git::BranchGitStateQuery {
                    branch_name: &branch.branch_name,
                    remote_branch: &remote_branch,
                    base_branch: &branch.base_branch,
                    fetch_mode: git::FetchMode::Never,
                    worktree_scope: git::WorktreeStatusScope::Indexed,
                    stack: inputs.query(),
                },
                git::EnvSource::Lite,
                |_| (),
            )
            .0
        }
    };
    review_stack_note(&state.stack, &branch.base_branch)
}

fn remote_state(
    store: &Arc<Store>,
    branch: &store::Branch,
    workspace_name: &str,
    stack: git::StackFlagsQuery<'_>,
) -> Option<git::BranchGitState> {
    let repo_path = crate::branches::resolve_branch_workspace_subpath(store, branch)
        .and_then(|subpath| match subpath.as_deref().map(str::trim) {
            Some(subpath) if !subpath.is_empty() => {
                crate::branches::resolve_workspace_repo_path(workspace_name, subpath)
                    .map_err(|e| e.to_string())
            }
            _ => Ok(".".to_string()),
        })
        .map_err(|e| log::warn!("No stack note for the review of branch {}: {e}", branch.id))
        .ok()?;
    // The key only paces fetches, and this build makes none.
    let cache_key = format!("review-stack-note:{workspace_name}:{}", branch.id);
    Some(git::compute_branch_git_state_batched_with(
        &cache_key,
        |script, args| {
            crate::branches::run_workspace_shell(workspace_name, script, args)
                .map_err(|e| e.to_string())
        },
        git::BatchedGitStateQuery {
            repo_path: &repo_path,
            branch_name: &branch.branch_name,
            base_branch: &branch.base_branch,
            fetch_mode: git::FetchMode::Never,
            worktree_scope: git::WorktreeStatusScope::Indexed,
            stack,
        },
    ))
}

#[cfg(test)]
mod tests;
