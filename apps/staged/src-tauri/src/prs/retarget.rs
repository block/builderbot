//! "Change base": give a branch another base, and its pull request with it.
//!
//! A branch's base is written when the branch is made, and from then on it
//! follows the branch's open pull request on GitHub ([`super::pr_status`]).
//! This is the one place a base is changed from Staged: to restack a branch
//! onto another parent, to repair a base that names a branch that is gone,
//! and to move a branch off a parent whose pull request was merged while its
//! branch was kept, which is the case GitHub does not retarget on its own.
//!
//! The order is the point:
//!
//! 1. The new base is checked: a name git would take, not the base the
//!    branch has, not the branch itself or a branch stacked on it, and not
//!    a branch of the project that origin does not have in full
//!    ([`refuse_unpushed_parent`]).
//! 2. A stale upstream is dropped ([`drop_upstream_on_base`]). It is a
//!    tracking entry Staged never read, and it would turn into a push target
//!    the moment the base changes, so it goes while the base is still the
//!    old one. A failure here stops the change with nothing written.
//! 3. An open pull request is retargeted on GitHub.
//! 4. The base is written, only once GitHub has accepted.
//!
//! GitHub goes before the store because the status poll writes GitHub's base
//! over the stored one whenever the two differ. With the store first, a poll
//! that ran between the two writes would read the new base, be told the old
//! one by GitHub, and put the old one back. With GitHub first, a poll can
//! only ever be told a base the store is about to have. A retarget GitHub
//! refuses leaves the base as it was.
//!
//! A branch with no pull request, or with one that is merged or closed, has
//! nothing to retarget: its stored base is the one that counts, and no `gh`
//! call is made. A pull request whose state has not been fetched yet is
//! retargeted like an open one; GitHub refuses if it is closed, and nothing
//! is written.

use std::path::Path;
use std::sync::Arc;

use crate::git;
use crate::stack::inputs::{
    base_would_loop, listed_project_branches, parent_with_base, ListedBranch,
};
use crate::stack::unpushed::{diverged_from_origin, parent_has_unpushed_commits, Unpushed};
use crate::store::{self, Store};

use super::context::resolve_branch_repo_and_subpath;
use super::pr_status::live_pull_request;

/// The write to GitHub a base change makes, behind a trait so the order and
/// the refusals are tested without `gh`.
pub(crate) trait PullRequestHost: Sync {
    /// Make pull request `pr_number` of `github_repo` target `base`, a bare
    /// branch name. The error is why GitHub did not.
    fn retarget(&self, github_repo: &str, pr_number: u64, base: &str) -> Result<(), String>;
}

/// GitHub through the `gh` CLI.
pub(crate) struct GitHubCli;

impl PullRequestHost for GitHubCli {
    fn retarget(&self, github_repo: &str, pr_number: u64, base: &str) -> Result<(), String> {
        git::retarget_pull_request(github_repo, pr_number, base).map_err(|e| e.to_string())
    }
}

/// The new base as a bare branch name, or why it cannot be one.
fn checked_base_name(base_branch: &str) -> Result<&str, String> {
    let name = git::branch_name_without_origin(base_branch.trim());
    if name.is_empty() {
        return Err("Enter the branch to base this branch on.".to_string());
    }
    crate::project_commands::check_branch_name(name)
        .map_err(|rule| format!("'{name}' is not a valid branch name: {rule}."))?;
    Ok(name)
}

/// Refuse a base that is the branch itself or a branch stacked on it,
/// directly or through other branches. Either would make the branch its own
/// ancestor.
///
/// The question is put to the stack resolver
/// ([`base_would_loop`]), so it is answered by the rule that decides what is
/// stacked on what. That covers a branch known by another name on origin, a
/// branch under another subpath of the repository, and a fork-headed branch,
/// which is never a parent.
fn refuse_own_stack(
    store: &Store,
    branch: &store::Branch,
    listed: &[ListedBranch],
    base: &str,
) -> Result<(), String> {
    let Some((own, worktree)) = listed.iter().find(|(listed, _)| listed.id == branch.id) else {
        return Ok(());
    };
    if base == crate::branches::origin_name_in_worktree(own, worktree.as_deref()) {
        return Err(format!(
            "'{base}' is this branch. A branch cannot be based on itself."
        ));
    }
    if base_would_loop(store, &branch.project_id, listed, &branch.id, base)? {
        return Err(format!(
            "'{base}' is stacked on this branch, so this branch cannot be based on it. \
             Change that branch's base first."
        ));
    }
    Ok(())
}

/// Refuse a base that is a branch of the project with commits origin lacks,
/// or one that is not on origin at all.
///
/// A branch's base is a branch on origin: its commits, its diff and its
/// rebase are all read against `origin/<base>`. Based on a project branch
/// that was never pushed, the branch has nothing to be read against and its
/// card fails to load. Based on one that is ahead of origin, it is compared
/// against less than the parent it is shown on. "New Branch on Top" refuses
/// both (`project_commands::add_branch::unpushed_parent`) and so does a
/// stacked pull request; this is the same rule
/// ([`parent_has_unpushed_commits`]) for the same parent, the one the stack
/// resolver gives the branch with the new base.
///
/// A base that names no branch of the project is not asked about. Whether
/// origin has such a branch is not something the clone can say: it fetches
/// the branches it is asked for, so a name it has no ref for may be a branch
/// nobody fetched yet. Telling the two apart takes a round trip to origin,
/// which "Change base" makes only for a pull request, where GitHub refuses
/// a base it does not have.
fn refuse_unpushed_parent(
    store: &Store,
    branch: &store::Branch,
    listed: &[ListedBranch],
    base: &str,
) -> Result<(), String> {
    let Some((index, name_on_origin)) =
        parent_with_base(store, &branch.project_id, listed, &branch.id, base)?
    else {
        return Ok(());
    };
    let (parent, worktree) = &listed[index];
    let unpushed = parent_has_unpushed_commits(parent, worktree.as_deref(), &name_on_origin)
        .map_err(|error| {
            format!(
                "Could not tell whether '{}' is pushed, so the base was not changed: {error}",
                parent.branch_name
            )
        })?;
    if unpushed {
        return Err(unpushed_parent_refusal(
            &parent.branch_name,
            worktree.as_deref(),
            &name_on_origin,
        ));
    }
    Ok(())
}

/// What "Change base" says of a parent that has to be on origin in full
/// first. `worktree` is the parent's checkout, which is there whenever the
/// parent was asked about.
fn unpushed_parent_refusal(parent: &str, worktree: Option<&str>, name_on_origin: &str) -> String {
    let compared = format!("compared against origin/{name_on_origin}. The base was not changed.");
    let standing = worktree.map_or(Unpushed::Ahead, |worktree| {
        Unpushed::read(Path::new(worktree), name_on_origin)
    });
    match standing {
        Unpushed::NotOnOrigin => format!(
            "Push '{parent}' first: it is not on origin, and a branch based on it is {compared}"
        ),
        Unpushed::Ahead => format!(
            "Push '{parent}' first: it has commits that are not on origin, and a branch based \
             on it is {compared}"
        ),
        Unpushed::Diverged => format!(
            "{} A branch based on it is {compared}",
            diverged_from_origin(parent, name_on_origin)
        ),
    }
}

/// Drop the branch's upstream if it is `old_base`, the base the branch is
/// leaving. Returns whether there was one. Only a local branch with a
/// worktree on disk has one to read: a remote branch's checkout is made with
/// `--no-track`.
///
/// While an upstream names the branch's base, Staged reads it as no
/// upstream at all ([`git::upstream_branch_name`]): it is what `git checkout
/// -b <branch> origin/<base>` leaves behind, not where the branch is pushed.
/// Once the base is another branch, the same entry would be read as the
/// branch's name on origin, and a push would go to the old base. So it is
/// dropped by whatever changes a base: "Change base" here, the status poll
/// when it follows GitHub ([`super::pr_status`]), and "Link anyway" when it
/// brings a pull request's base (`pr_detection::link_branch_pr`). Dropping
/// it early is harmless, since it is not read while the base still names
/// it.
pub(super) fn drop_upstream_on_base(
    store: &Store,
    branch: &store::Branch,
    old_base: &str,
) -> Result<bool, String> {
    if branch.branch_type == store::BranchType::Remote {
        return Ok(false);
    }
    let Some(workdir) = store
        .get_workdir_for_branch(&branch.id)
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    let worktree = Path::new(&workdir.path);
    if !worktree.exists() {
        return Ok(false);
    }
    let dropped = git::unset_upstream_on_base(worktree, &branch.branch_name, old_base)
        .map_err(|e| e.to_string())?;
    if dropped {
        log::info!(
            "Branch {}: dropped the upstream on its old base {old_base}",
            branch.id
        );
    }
    Ok(dropped)
}

/// Change the base of `branch_id` to `base_branch` (with or without
/// `origin/`), retargeting its open pull request first. Returns the base as
/// stored, an `origin/` ref. See the module docs for the order.
///
/// Blocking: store reads, up to three `git config` calls, up to two bounded
/// git reads in the worktree of a project branch the base names, and one
/// `gh` call when the branch has an open pull request.
pub(crate) fn change_branch_base_with(
    store: &Arc<Store>,
    host: &dyn PullRequestHost,
    branch_id: &str,
    base_branch: &str,
) -> Result<String, String> {
    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
    let base = checked_base_name(base_branch)?;
    if base == git::branch_name_without_origin(branch.base_branch.trim()) {
        return Err(format!("This branch is already based on '{base}'."));
    }
    let listed = listed_project_branches(store, &branch.project_id)?;
    refuse_own_stack(store, &branch, &listed, base)?;
    refuse_unpushed_parent(store, &branch, &listed, base)?;

    // Resolved before anything is changed, so a branch whose repository
    // cannot be found is refused whole.
    let pull_request = match live_pull_request(&branch) {
        Some(pr_number) => {
            let project = store
                .get_project(&branch.project_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Project not found: {}", branch.project_id))?;
            let (github_repo, _) = resolve_branch_repo_and_subpath(store, &project, &branch)?;
            Some((github_repo, pr_number))
        }
        None => None,
    };

    drop_upstream_on_base(store, &branch, &branch.base_branch).map_err(|e| {
        format!(
            "Could not stop '{}' tracking its old base, so its base was not changed: {e}",
            branch.branch_name
        )
    })?;

    if let Some((github_repo, pr_number)) = &pull_request {
        host.retarget(github_repo, *pr_number, base).map_err(|e| {
            format!(
                "GitHub did not retarget PR #{pr_number} to '{base}', so the base was not \
                 changed: {}",
                e.trim()
            )
        })?;
    }

    let stored = git::origin_ref_for_branch(base);
    store
        .update_branch_base(&branch.id, &stored)
        .map_err(|e| match &pull_request {
            Some((_, pr_number)) => format!(
                "PR #{pr_number} now targets '{base}' on GitHub, but the base could not be \
                 saved: {e}. It is read from GitHub again on the next refresh."
            ),
            None => e.to_string(),
        })?;
    log::info!(
        "Branch {}: base changed from {} to {stored}{}",
        branch.id,
        branch.base_branch,
        match &pull_request {
            Some((_, pr_number)) => format!(", after retargeting PR #{pr_number}"),
            None => String::new(),
        }
    );
    Ok(stored)
}

/// [`change_branch_base_with`] against GitHub. Blocking, like it: the
/// `change_branch_base` command and the web-mode `dispatch()` arm each hand
/// it to the blocking pool, where it runs to its end whether or not the
/// caller is still there. A browser that goes away after GitHub was
/// retargeted still leaves the base written.
pub(crate) fn change_base_of_branch(
    store: &Arc<Store>,
    branch_id: &str,
    base_branch: &str,
) -> Result<String, String> {
    change_branch_base_with(store, &GitHubCli, branch_id, base_branch)
}
