//! What a control caller (`stagedctl`) asks of project creation, repo
//! attachment and adding a branch to an attached repo, turned into the
//! requests the shared bodies take.
//!
//! A desktop form checks its fields as the user fills them in, then submits
//! arguments the shared bodies trust. A control caller has no form and sends
//! what was typed, so the same checks run here, ahead of any write:
//!
//! - The repository is resolved by [`resolve_repo_spec`]: its name as GitHub
//!   spells it, the subpath, the monorepo rule, the pull request and the
//!   base branch.
//! - A project name already in use is refused here when that is certain
//!   before the repository is resolved. The shared body checks again with
//!   the name as it will be stored.
//! - A remote project is refused when `sq` is missing. The desktop form
//!   never offers one then, and the shared body would quietly create a local
//!   project instead.
//! - A branch the same repo already has in the project is refused: its
//!   checkout would fail in the background, where only the log would say so.
//!   The shared body repeats this beside its write (`branch_in_use`).
//! - A branch added to an attached repo is resolved against that repo: the
//!   name, the pull request and the base. The repo row decides the
//!   repository and the subpath, which were checked when it was attached.
//!
//! The pull request's description rides along as a [`PrNote`], which the
//! shared bodies save once the rows exist. The forms write that note with a
//! second command.
//!
//! Every lookup here blocks on `gh`, so the entry points run on the
//! blocking pool. They write nothing: a request dropped while they wait
//! leaves no trace.

use std::sync::Arc;

use super::add_branch::{repo_of_local_project, AddProjectBranchRequest};
use super::add_repo::AddProjectRepoRequest;
use super::branch_in_use::{ensure_branch_is_free, BranchAsk};
use super::create::{ensure_a_name_is_free, required_name, CreateProjectRequest, ProjectCreator};
use super::pr_note::PrNote;
use super::repo_spec::{
    normalize_subpath, resolve_repo_spec, GitHubCli, RepoHost, RepoSpecRequest, ResolvedRepoSpec,
};
use crate::blox;
use crate::control_server::ControlGrant;
use crate::store::Store;

impl ProjectCreator {
    /// The creator a control grant is: its actor, a session or a connected
    /// app. Either may create any number of projects. The scope check
    /// refuses `create_project` to an app confined to a single project.
    pub(crate) fn for_grant(grant: &ControlGrant) -> Self {
        Self {
            actor: grant.actor.started_by(),
        }
    }
}

/// What a control caller asks for when creating a project.
#[derive(Debug, Clone, Default)]
pub(crate) struct ControlCreateProject {
    pub name: String,
    /// Whether the project's branches run in a Blox workspace.
    pub remote: bool,
    /// The repository to create the project with, as the caller typed it.
    pub repo: Option<RepoSpecRequest>,
}

/// What a control caller asks for when adding a repository to a project.
#[derive(Debug, Clone, Default)]
pub(crate) struct ControlAddRepo {
    /// The repository, as the caller typed it.
    pub repo: RepoSpecRequest,
    /// Why the repo is being added, shown on its branch card.
    pub reason: Option<String>,
}

/// What a control caller asks for when adding a branch to a repository the
/// project already has.
#[derive(Debug, Clone, Default)]
pub(crate) struct ControlAddBranch {
    /// The repo row the branch goes on.
    pub project_repo_id: String,
    /// An existing branch of the repository or a new name, as the caller
    /// typed it. Required unless a pull request brings its own.
    pub branch_name: Option<String>,
    /// A pull request to check out. A `branch_name` given with it must be
    /// its head branch.
    pub pr_number: Option<u64>,
    /// The branch a new branch starts from, when the caller chooses one.
    pub base: Option<String>,
}

/// Check a control caller's create-project request and fill it in. See
/// [`create_project_request`] for the rules.
pub(crate) async fn control_create_project_request(
    store: Arc<Store>,
    creator: ProjectCreator,
    ask: ControlCreateProject,
) -> Result<CreateProjectRequest, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // Only a remote request cares, and the first answer costs a PATH
        // probe.
        let remote_available = ask.remote && blox::is_sq_available();
        create_project_request(&GitHubCli, &store, creator, ask, remote_available)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Check a control caller's add-repo request and fill it in. See
/// [`add_repo_request`] for the rules.
pub(crate) async fn control_add_repo_request(
    store: Arc<Store>,
    project_id: String,
    ask: ControlAddRepo,
) -> Result<AddProjectRepoRequest, String> {
    tauri::async_runtime::spawn_blocking(move || {
        add_repo_request(&GitHubCli, &store, &project_id, ask)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Check a control caller's add-branch request and fill it in. See
/// [`add_branch_request`] for the rules.
///
/// The project session's `add_repo_branch` tool resolves its request here
/// too: an agent's call is typed like a control caller's, with no form to
/// have checked it.
pub(crate) async fn control_add_branch_request(
    store: Arc<Store>,
    project_id: String,
    ask: ControlAddBranch,
) -> Result<AddProjectBranchRequest, String> {
    tauri::async_runtime::spawn_blocking(move || {
        add_branch_request(&GitHubCli, &store, &project_id, ask)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The create-project request a control caller's ask becomes. The checks run
/// cheapest first, so nothing asks GitHub about a request that is refused
/// anyway: the name, a name already in use, `sq` for a remote project, then
/// the repository.
///
/// The name check only saves the lookups. It refuses a taken name only when
/// every name the project could be stored under is taken
/// (`create::ensure_a_name_is_free`), and the shared body checks the name as
/// it will be stored.
fn create_project_request(
    host: &dyn RepoHost,
    store: &Store,
    creator: ProjectCreator,
    ask: ControlCreateProject,
    remote_available: bool,
) -> Result<CreateProjectRequest, String> {
    let ControlCreateProject { name, remote, repo } = ask;
    let trimmed = required_name(&name)?;
    let subpath = repo
        .as_ref()
        .and_then(|repo| normalize_subpath(repo.subpath.as_deref()));
    ensure_a_name_is_free(store, trimmed, subpath.as_deref())?;
    if remote && !remote_available {
        return Err(
            "A remote project needs the `sq` CLI to provision its workspace, and Staged \
             could not find it. Create a local project, or install `sq` and restart Staged."
                .to_string(),
        );
    }
    let location = Some(if remote { "remote" } else { "local" }.to_string());
    let Some(repo) = repo else {
        return Ok(CreateProjectRequest {
            name,
            location,
            created_by: Some(creator),
            ..Default::default()
        });
    };

    let resolved = resolve_repo_spec(host, repo)?;
    let pr_note = pr_note(&resolved);
    Ok(CreateProjectRequest {
        name,
        github_repo: Some(resolved.github_repo),
        location,
        subpath: resolved.subpath,
        branch_name: resolved.branch_name,
        pr_number: resolved.pull_request.map(|pr| pr.number),
        default_branch: resolved.base,
        head_repo: resolved.head_repo,
        created_by: Some(creator),
        pr_note,
    })
}

/// The add-repo request a control caller's ask becomes: the repository
/// resolved, and its branch known to be free in the project.
///
/// A control caller never chooses the primary repo. The app has no way to
/// change it back, and the control surface offers only what the user can
/// undo.
fn add_repo_request(
    host: &dyn RepoHost,
    store: &Store,
    project_id: &str,
    ask: ControlAddRepo,
) -> Result<AddProjectRepoRequest, String> {
    // The shared body refuses a missing project too, but only after the
    // lookups below.
    store
        .get_project(project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Project not found: {project_id}"))?;

    let resolved = resolve_repo_spec(host, ask.repo)?;
    // Checked again beside the write (`refuse_branch_in_use` below), where a
    // parallel add of the same branch is seen. This one saves the caller the
    // wait for a workspace check when the branch is plainly taken.
    if let Some(branch) = resolved.branch_name.as_deref() {
        ensure_branch_is_free(
            store,
            project_id,
            &BranchAsk {
                github_repo: &resolved.github_repo,
                branch,
                pr_number: resolved.pull_request.as_ref().map(|pr| pr.number),
            },
        )?;
    }
    let pr_note = pr_note(&resolved);
    Ok(AddProjectRepoRequest {
        github_repo: resolved.github_repo,
        branch_name: resolved.branch_name,
        subpath: resolved.subpath,
        set_as_primary: None,
        reason: ask
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(ToOwned::to_owned),
        pr_number: resolved.pull_request.map(|pr| pr.number),
        default_branch: resolved.base,
        head_repo: resolved.head_repo,
        pr_note,
        refuse_branch_in_use: true,
    })
}

/// The add-branch request a control caller's ask becomes: the branch
/// resolved against the repository the repo row names.
///
/// What needs no lookup is refused first: a repo row that is not the
/// project's, a remote project, a request that names neither a branch nor a
/// pull request, and a branch name the repository plainly has in the
/// project already. A pull request given by number alone is judged at the
/// write, once its head branch is known. Every request is: the shared body
/// refuses a branch in use under the lock it writes under.
///
/// The repository is the repo row's and not the caller's to name. A pull
/// request that GitHub has only in the repository this one was forked from
/// is refused: its branch can be fetched from that repository alone, which
/// is another one to attach.
fn add_branch_request(
    host: &dyn RepoHost,
    store: &Store,
    project_id: &str,
    ask: ControlAddBranch,
) -> Result<AddProjectBranchRequest, String> {
    let ControlAddBranch {
        project_repo_id,
        branch_name,
        pr_number,
        base,
    } = ask;
    let repo = repo_of_local_project(store, project_id, &project_repo_id)?;
    let branch_name = branch_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned);
    match (&branch_name, pr_number) {
        (None, None) => {
            return Err(format!(
                "Give a branch name or a pull request: '{}' already has a branch in this \
                 project, so a new one cannot take the project's name.",
                repo.github_repo
            ));
        }
        (Some(branch), _) => ensure_branch_is_free(
            store,
            project_id,
            &BranchAsk {
                github_repo: &repo.github_repo,
                branch,
                pr_number,
            },
        )?,
        (None, Some(_)) => {}
    }

    let resolved = resolve_repo_spec(
        host,
        RepoSpecRequest {
            github_repo: repo.github_repo.clone(),
            // The repo row's subpath was checked when it was attached, and
            // a monorepo's root was accepted then.
            subpath: None,
            allow_monorepo_root: true,
            branch_name,
            pr_number,
            base,
        },
    )?;
    if let Some(pr) = &resolved.pull_request {
        if !resolved.github_repo.eq_ignore_ascii_case(&repo.github_repo) {
            return Err(format!(
                "Pull request #{} is in '{}', not in '{}', the repository the branch would \
                 be added to. Add '{}' to the project to check it out.",
                pr.number, resolved.github_repo, repo.github_repo, resolved.github_repo
            ));
        }
    }
    let pr_note = pr_note(&resolved);
    let branch_name = resolved
        .branch_name
        .ok_or_else(|| "The branch to add could not be resolved.".to_string())?;
    Ok(AddProjectBranchRequest {
        project_repo_id,
        branch_name,
        pr_number: resolved.pull_request.map(|pr| pr.number),
        default_branch: resolved.base,
        head_repo: resolved.head_repo,
        pr_note,
    })
}

/// The note for the pull request a resolved repo belongs to: the one asked
/// for by number, or the open one found for the caller's branch. The forms
/// write a note in both cases.
fn pr_note(resolved: &ResolvedRepoSpec) -> Option<PrNote> {
    resolved
        .pull_request
        .as_ref()
        .map(|pr| PrNote::for_pull_request(pr.number, &pr.title, &pr.body))
}

#[cfg(test)]
mod tests;
