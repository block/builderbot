mod branch_config;
mod cli;
mod commit;
pub mod config_apply;
mod diff;
mod env;
mod files;
pub mod github;
mod independent;
mod index_refresh;
mod post_checkout_hook;
mod rebase;
mod refs;
mod restack;
mod stack_flags;
mod state;
#[cfg(test)]
mod state_lock_tests;
#[cfg(test)]
mod state_tests;
mod status_parse;
mod types;
mod upstream;
mod worktree;

pub use branch_config::{read_branch_config_snapshot, BranchConfigSnapshot};
pub(crate) use cli::configure_captured;
pub(crate) use cli::invalidate_shell_env;
#[cfg(test)]
pub(crate) use cli::own_config_only::OwnConfigOnly;
pub(crate) use cli::prewarm_shell_env;
pub(crate) use cli::run as cli_run;
pub(crate) use cli::run_lite_or_captured as cli_run_lite_or_captured;
pub(crate) use cli::run_smart as cli_run_smart;
#[cfg(test)]
pub(crate) use cli::shell_env_calls;
pub(crate) use cli::wait_for_shell_env;
pub(crate) use cli::wait_out_and_invalidate_shell_env;
pub use cli::{EnvSource, GitError};
pub use commit::commit;
pub use diff::{get_file_diff, get_unified_diff, list_diff_files};
pub(crate) use env::strip_git_env;
pub use files::{get_file_at_ref, search_files};
pub use github::{
    check_github_auth, check_monorepo_modules, create_pull_request, detect_default_branch_for_repo,
    ensure_local_clone, ensure_local_clone_with_progress, fetch_for_worktree, fetch_github_repo,
    fetch_pr, fetch_pr_status, fetch_pr_status_for_repo, fetch_pr_url,
    invalidate_cache as invalidate_pr_cache, list_branches_for_repo, list_github_orgs,
    list_github_repos, list_issues, list_issues_for_repo, list_prs_for_head_branch,
    list_pull_requests, list_pull_requests_for_repo, list_repo_directories, list_user_repos,
    post_single_comment_to_github, prune_remote_for_repo, resolve_default_branch,
    retarget_pull_request, search_github_repos, search_issues, search_pull_requests,
    update_clone_to_remote_head, update_comment_on_github, update_pull_request,
    validate_subpath_in_repo, ChecksSummary, CreatePrResult, FailedCheck, GitHubAuthStatus,
    GitHubCommentResult, GitHubRepo, HeadBranchPr, Issue, PrListState, PrStatus, PullRequest,
};
/// The two-worktree fixture of the independent session helpers, for tests
/// elsewhere that need a branch worktree and a side worktree.
#[cfg(test)]
pub(crate) use independent::tests as independent_fixture;
pub use independent::{
    abort_operation, clone_of_side_worktree, delete_kept_ref, discard_integration_snapshot,
    discard_integration_snapshot_keeping_changes, discard_landing_marks,
    integration_snapshot_namespace, keep_changes, keep_uncommitted_state, kept_changes_namespace,
    list_independent_worktrees, list_independent_worktrees_in, list_kept_changes,
    list_kept_commit_files, list_kept_refs, list_landing_marks, list_pinned_integration_snapshots,
    list_range_changed_paths, list_range_commits, list_uncommitted_paths, mark_landing,
    marked_landing, operation_in_progress, pinned_integration_snapshot, range_landed_at,
    restamp_kept_refs, restore_worktree_to_snapshot, shared_git_dir, snapshot_uncommitted_changes,
    validate_integrated_worktree, GitOperation, HeadLeftAlone, IndependentWorktreeDir,
    IntegratedWorktree, IntegrationInvalid, KeptChanges, KeptFiles, KeptRef, KeptState,
    PinnedSnapshot, RangeCommit, RestoreFailed, RestoreOutcome, SetAside, SinceSnapshot,
    UncommittedPaths, WorktreeSnapshot,
};
#[cfg(test)]
pub(crate) use independent::{keep_changes_at, restamp_kept_refs_at};
pub use index_refresh::refresh_worktree_index;
#[cfg(test)]
pub(crate) use post_checkout_hook::STOCK_GIT_LFS_POST_CHECKOUT;
pub use post_checkout_hook::{
    post_checkout_hooks_for_worktree, post_checkout_hooks_to_come, PostCheckoutHooks,
    PostCheckoutHooksToCome,
};
pub use rebase::{rebase_preserving_merge_edits_command, HAND_EDIT_COMMIT_SUBJECT_PREFIX};
pub use refs::{
    branch_name_without_origin, detect_default_branch, detect_default_branch_from_remote,
    get_current_branch, get_remote_url, get_repo_root, is_ancestor, list_branches, list_refs,
    merge_base, origin_head_branch, origin_ref_for_branch, prune_remote, resolve_ref, BranchRef,
};
pub use restack::{
    carried_parent_guard_command, restack_by_hand_note, restack_command, squash_by_hand_note,
    REBASE_FIRST, RESTACK_FIRST,
};
pub use stack_flags::{
    MergedParentHead, ParentCommits, StackFlagsInputs, StackFlagsQuery, StackGitState,
    MAX_MERGED_PARENTS,
};
pub use state::{
    compute_branch_git_snapshot_batched, compute_branch_git_state,
    compute_branch_git_state_batched, compute_branch_git_state_batched_with,
    compute_local_branch_git_state, compute_local_branch_git_state_bounded,
    compute_local_branch_git_state_with, ensure_fast_forward_pullable, fast_forward_to_ref,
    update_repo_fetch_cache, BaseGitState, BatchedBranchGitSnapshot, BatchedGitStateQuery,
    BoundedGitState, BranchGitState, BranchGitStateQuery, FetchGitState, FetchMode, FetchStatus,
    UpstreamGitState, UpstreamRelation, WorktreeGitState, WorktreeStatusScope,
};
pub use types::*;
pub use upstream::{unset_upstream_on_base, upstream_branch_name, upstream_branch_name_with};
pub(crate) use worktree::force_delete_branch;
/// For tests that make a worktree where Staged's layout puts it.
#[cfg(test)]
pub(crate) use worktree::seams as worktree_seams;
pub use worktree::{
    branch_exists, can_run_hooks_on_request, create_detached_worktree,
    create_detached_worktree_without_hooks, create_worktree, create_worktree_at_path,
    create_worktree_for_existing_branch, create_worktree_for_existing_branch_at_path,
    create_worktree_for_existing_branch_without_lfs_smudge, create_worktree_from_pr,
    create_worktree_from_pr_at_path, discard_worktree_changes, fetch_origin_branch,
    fetch_pr_head_sha, get_commits_since_base, get_full_commit_log, get_head_sha,
    get_parent_commit, has_origin_branch, has_unpushed_commits, has_upstream,
    independent_worktree_containing, independent_worktree_path_for, independent_worktree_root_for,
    list_worktree_change_paths, list_worktrees, move_worktree, origin_has_commits_head_lacks,
    parse_branch_commit_line, parse_worktree_status_paths, project_worktree_path_for,
    project_worktree_root_for, prune_worktrees, remote_branch_exists, remove_worktree,
    remove_worktree_keeping_branch, reset_to_commit, run_post_checkout_as_for_a_new_worktree,
    set_upstream_to_origin, set_upstream_to_origin_or_unset, switch_branch,
    switch_detached_worktree_to_branch, update_branch_from_pr, worktree_path_for,
    BranchCommitFields, CommitInfo, UpdateFromPrResult, WorktreeChangePaths,
    BRANCH_COMMIT_LOG_FORMAT,
};
