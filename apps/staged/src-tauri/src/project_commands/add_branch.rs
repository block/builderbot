//! Adding a branch to a repository a project already has: the store write,
//! then the background setup.
//!
//! [`add_project_repo`](super::add_repo) attaches a repository and writes
//! the first branch on its repo row. This writes a later branch on the same
//! row, so a project can hold several branches of one repository side by
//! side. Nothing about the repository changes: its row, its subpath and the
//! project's primary repo stay as they are.
//!
//! Local projects only. A local branch gets a worktree of its own, at a path
//! that already includes the branch name. A remote project's workspace has
//! one checkout per repository, which its branches would have to take turns
//! in, so a second branch there is refused.

use std::sync::Arc;

use super::branch_in_use::{self, BranchAsk};
use super::branch_name::check_branch_name;
use super::pr_note::PrNote;
use super::repo_spec::invalid_branch_name;
use super::setup::spawn_project_repo_setup;
use crate::stack::inputs::NewBranch;
use crate::store::{self, Store};
use crate::{branches, git, BranchWithWorkdir};

mod unpushed_parent;

/// What a caller asks for when adding a branch to a repository the project
/// already has. Not persisted: it is the argument list of the
/// `add_project_branch` command, gathered so the Tauri command and the
/// web/control `dispatch` arm hand the shared body the same thing.
#[derive(Debug, Clone, Default)]
pub(crate) struct AddProjectBranchRequest {
    /// The repo row the branch goes on. It must be one of the project's.
    pub project_repo_id: String,
    /// The branch: a new name, an existing branch on origin, or a pull
    /// request's head branch. Unlike the first branch of a repo it is never
    /// inferred, since the name inferred from the project's is the first
    /// branch's.
    pub branch_name: String,
    pub pr_number: Option<u64>,
    /// The branch the new branch starts from: a branch on origin, with or
    /// without the `origin/` prefix, or a pull request's base. Blank means
    /// the repository's default branch, detected with `gh`. Named as
    /// `add_project_repo` names it, so the two commands take one argument
    /// for it.
    pub default_branch: Option<String>,
    /// The fork a pull request's head lives in, when it isn't the
    /// repository itself.
    pub head_repo: Option<String>,
    /// The pull request's description, saved as a project note once the
    /// branch is written. The desktop form leaves it unset and writes the
    /// note itself.
    pub pr_note: Option<PrNote>,
}

/// Add a branch to a repository the project already has and start the
/// branch's background setup: its worktree, then the repo's prerun actions.
///
/// The one body behind the `add_project_branch` Tauri command and the
/// web/control `dispatch` arm, so neither can write the row and skip the
/// setup.
///
/// Blocking: it reads and writes the store, and asks `gh` for the default
/// branch when no base was given. Both callers run it on the blocking pool,
/// which also means a request future dropped part-way (see the `web_server`
/// module docs) cannot interrupt it: the closure runs to its end, so the
/// branch has either its row and its setup started, or nothing.
pub(crate) fn add_project_branch_and_setup(
    app_handle: tauri::AppHandle,
    store: Arc<Store>,
    project_id: String,
    request: AddProjectBranchRequest,
) -> Result<BranchWithWorkdir, String> {
    let branch = add_project_branch_with(
        &store,
        &project_id,
        request,
        &git::resolve_default_branch,
        |branch| {
            // A local branch never provisions a workspace.
            spawn_project_repo_setup(
                app_handle,
                Arc::clone(&store),
                project_id.clone(),
                branch.id.clone(),
                false,
                "add_project_branch",
            );
        },
    )?;
    // The worktree is the setup's to make, so the branch has no path yet.
    Ok(branches::to_branch_with_workdir(branch, None))
}

/// The store write for adding a branch to a repository the project already
/// has, without the background setup.
///
/// For the project session's `add_repo_branch` tool, which runs the setup
/// inline so that it can tell the agent whether the branch is ready for a
/// session. Every other caller goes through
/// [`add_project_branch_and_setup`].
///
/// Blocking, like that function: call it on the blocking pool.
pub(crate) fn add_project_branch_impl(
    store: &Store,
    project_id: &str,
    request: AddProjectBranchRequest,
) -> Result<store::Branch, String> {
    add_project_branch_with(
        store,
        project_id,
        request,
        &git::resolve_default_branch,
        |_| {},
    )
}

/// [`add_project_branch_and_setup`] with its two steps outside the store
/// passed in, so the rules can be tested without `gh` or an app handle.
///
/// `resolve_base` is `git::resolve_default_branch`: the base as
/// `origin/<branch>`, asking GitHub for the repository's default branch when
/// none was given. `start_setup` starts the background setup of the branch
/// just written. It is called once, after the row and the note are written,
/// and not at all for a request that is refused.
///
/// The refusals, cheapest first, each ahead of the write:
///
/// - a blank name, or one git would refuse;
/// - a project or repo row that does not exist, or a repo row of another
///   project;
/// - a remote project;
/// - a branch the repository already has in the project, by name or by pull
///   request, on this repo row or on another attachment of the same
///   repository (see `branch_in_use`);
/// - a branch on top of a project branch that has commits origin lacks (see
///   `unpushed_parent`). A pull request is exempt: its branch exists, on the
///   base GitHub has for it.
///
/// The project and the repo row are read again after the wait on GitHub,
/// since either can change during it. The branch is judged free there too,
/// under the lock the row is written under, so of two parallel adds of one
/// branch exactly one is written.
pub(super) fn add_project_branch_with(
    store: &Store,
    project_id: &str,
    request: AddProjectBranchRequest,
    resolve_base: &dyn Fn(Option<String>, &str) -> String,
    start_setup: impl FnOnce(&store::Branch),
) -> Result<store::Branch, String> {
    let AddProjectBranchRequest {
        project_repo_id,
        branch_name,
        pr_number,
        default_branch,
        head_repo,
        pr_note,
    } = request;
    crate::project_transfer::ensure_project_not_transferring(project_id)?;

    let branch_name = branch_name.trim();
    if branch_name.is_empty() {
        return Err(
            "A branch name is required to add a branch to a repository the project \
             already has."
                .to_string(),
        );
    }
    check_branch_name(branch_name).map_err(|rule| invalid_branch_name(branch_name, rule))?;

    // Read before the wait on GitHub for the repository's name, and so that
    // a request that is refused anyway is refused without that wait.
    let github_repo = repo_of_local_project(store, project_id, &project_repo_id)?.github_repo;
    let base = resolve_base(default_branch, &github_repo);

    // Again, now the wait is behind us: a transfer to a workspace that began
    // during it read the project's branches without this one, and one that
    // already finished made the project remote. The repo row can have gone
    // too, with its last branch.
    crate::project_transfer::ensure_project_not_transferring(project_id)?;
    if pr_number.is_none() {
        // Ahead of the claim, which other adds wait on: this spawns git.
        unpushed_parent::refuse_unpushed_parent(
            store,
            project_id,
            &NewBranch {
                github_repo: &github_repo,
                branch_name,
                base: &base,
            },
        )?;
    }
    let adding = branch_in_use::claim_free_branch(
        store,
        project_id,
        &BranchAsk {
            github_repo: &github_repo,
            branch: branch_name,
            pr_number,
        },
    )?;
    let repo = repo_of_local_project(store, project_id, &project_repo_id)?;

    let mut branch = store::Branch::new(project_id, branch_name, &base)
        .with_project_repo(&repo.id)
        .with_head_repo(head_repo);
    if let Some(pr) = pr_number {
        branch = branch.with_pr(pr);
    }
    // A repo row removed since the read just above fails the insert on the
    // branch's foreign key, so no branch is written without its row.
    store.create_branch(&branch).map_err(|e| e.to_string())?;
    drop(adding);

    if let Some(note) = &pr_note {
        note.write(store, project_id, "add_project_branch");
    }
    start_setup(&branch);
    Ok(branch)
}

/// The repo row a branch is being added to, once it is known to be one of
/// `project_id`'s and the project is local.
///
/// The row is found by its id alone, so the project is compared here. A
/// control caller's reach is decided by the `projectId` it sends
/// (`web_server::control_scope`), and a row of another project under that
/// id would put a branch where the caller has no reach.
pub(super) fn repo_of_local_project(
    store: &Store,
    project_id: &str,
    project_repo_id: &str,
) -> Result<store::ProjectRepo, String> {
    let project = store
        .get_project(project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Project not found: {project_id}"))?;
    let repo = store
        .get_project_repo(project_repo_id)
        .map_err(|e| e.to_string())?
        .filter(|repo| repo.project_id == project_id)
        .ok_or_else(|| format!("Repository not found in this project: {project_repo_id}"))?;
    if project.location == store::ProjectLocation::Remote {
        return Err(format!(
            "Cannot add another branch of '{}' to '{}': it is a remote project, and a \
             workspace has one checkout per repository.",
            repo.github_repo, project.name
        ));
    }
    Ok(repo)
}

#[cfg(test)]
mod tests;
