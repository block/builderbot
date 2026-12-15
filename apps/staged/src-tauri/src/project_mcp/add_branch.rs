//! `add_repo_branch`: a project session adds a branch to a repository the
//! project already has.
//!
//! A tool of its own, not a second meaning of `add_project_repo`. That
//! tool's contract is "attach a repository, refuse one already attached",
//! and an agent that retries an add must not end up with a second branch
//! it did not ask for.
//!
//! The call is three steps, and only the last is the tool's own:
//!
//! 1. The request is checked like a `stagedctl` caller's
//!    (`project_commands::control_add_branch_request`): an agent has no
//!    form either, so the name, the base and a pull request the branch
//!    already has are resolved against GitHub before anything is written.
//! 2. The branch row is written by the body every surface shares
//!    (`project_commands::add_project_branch_impl`), which refuses a remote
//!    project and a branch the repository already has in the project.
//! 3. The worktree is made before the reply ([`super::branch_setup`]), so
//!    the reply can say whether a session can start on the branch.

use std::sync::Arc;

use rmcp::schemars;

use super::branch_setup::BranchSetup;
use super::repo_target::{find_project_repo, repo_label};
use super::ProjectToolsHandler;
use crate::project_commands::ControlAddBranch;
use crate::store::{Branch, ProjectRepo, Store};

pub(super) const DESCRIPTION: &str = "Add another branch to a repository that is already in \
the current project, so that the project holds several branches of it side by side. Use this \
when work in that repository belongs on a branch of its own, for example a change that should \
be a separate pull request. Each branch has its own worktree, its own history of notes, commits \
and reviews, and its own session queue. To add a repository the project does not have, use \
`add_project_repo` instead. The `repo` + `subpath` combination must exactly match an entry \
already in the project. A name the repository already has in the project is refused. Not \
available in a remote project, where a workspace has one checkout per repository. Returns once \
the branch's worktree is ready; any setup actions then run in the background. After this the \
repository has several branches, so `start_repo_session` calls for it must pass `branch`.";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(super) struct AddRepoBranchParams {
    /// GitHub repo slug of a repository already in the project, e.g. "org/repo".
    pub repo: String,
    /// Subpath within the repository (for monorepos), e.g. "packages/api".
    /// Must match exactly the subpath used when the repo was added to the project.
    /// Use `null` / omit if the repo was added without a subpath (whole-repo).
    pub subpath: Option<String>,
    /// Name of the branch to add: a new name, or a branch the repository
    /// already has on GitHub, which is then checked out with its open pull
    /// request if it has one. Required: the name inferred from the project's
    /// belongs to the repository's first branch.
    pub branch_name: String,
    /// Base branch the new branch starts from (e.g. "main", "develop"). It
    /// must be a branch the repository has on GitHub, so a branch of this
    /// project that has not been pushed cannot be a base. If omitted, the
    /// repository's default branch is used, or the base of the pull request
    /// when `branch_name` is a branch with an open one.
    pub base_branch: Option<String>,
}

/// The repo row a call names and the request to add a branch to it, as the
/// shared resolver takes it. Reads the store; nothing is written.
pub(super) fn add_branch_ask(
    store: &Store,
    project_id: &str,
    params: &AddRepoBranchParams,
) -> Result<(ProjectRepo, ControlAddBranch), String> {
    let repo = find_project_repo(store, project_id, &params.repo, params.subpath.as_deref())?;
    let branch_name = params.branch_name.trim();
    if branch_name.is_empty() {
        return Err(format!(
            "`branch_name` is required: '{}' already has a branch in this project, so a new \
             one cannot take the project's name.",
            repo.github_repo
        ));
    }
    let ask = ControlAddBranch {
        project_repo_id: repo.id.clone(),
        branch_name: Some(branch_name.to_string()),
        pr_number: None,
        base: params.base_branch.clone(),
    };
    Ok((repo, ask))
}

/// `add_repo_branch`'s reply once the branch row is written.
///
/// It names the branch as the project has it, which is what
/// `start_repo_session` takes as `branch`. A branch whose worktree could
/// not be made is still in the project, so the reply says what that leaves:
/// no session can start on it, and the repository's other branches have to
/// be named from now on.
pub(super) fn added_branch_reply(
    repo: &ProjectRepo,
    branch: &Branch,
    setup: &BranchSetup,
) -> String {
    let name = &branch.branch_name;
    let pull_request = branch
        .pr_number
        .map(|number| format!(" (pull request #{number})"))
        .unwrap_or_default();
    let added = format!(
        "Added branch `{name}`{pull_request} to {} in this project",
        repo_label(repo)
    );
    let address = format!(
        "The repository now has several branches here, so pass `branch` to start_repo_session: \
         \"{name}\" for this one."
    );
    match setup {
        BranchSetup::WorktreeReady {
            runs_setup_actions: true,
        } => format!(
            "{added} — the worktree is ready; setup actions are running in the background. \
             {address}"
        ),
        BranchSetup::WorktreeReady {
            runs_setup_actions: false,
        } => format!("{added} — the worktree is ready. {address}"),
        // Not reached today: a remote project is refused before the write.
        BranchSetup::Remote => format!("{added}. {address}"),
        BranchSetup::WorktreeFailed(cause) => format!(
            "{added} ({cause}). The branch is in the project without a worktree, so no session \
             can start on it until its setup succeeds; the user can retry the setup or delete \
             the branch in the app. {address}"
        ),
    }
}

impl ProjectToolsHandler {
    /// The `add_repo_branch` tool's body.
    pub(super) async fn add_repo_branch_now(&self, params: AddRepoBranchParams) -> String {
        let (repo, ask) = match self
            .blocking(move |handler| add_branch_ask(&handler.store, &handler.project_id, &params))
            .await
            .and_then(|ask| ask)
        {
            Ok(ask) => ask,
            Err(e) => return format!("Error adding branch: {e}"),
        };

        // Asks GitHub about the name and the base, on the blocking pool,
        // and writes nothing.
        let request = match crate::project_commands::control_add_branch_request(
            Arc::clone(&self.store),
            self.project_id.clone(),
            ask,
        )
        .await
        {
            Ok(request) => request,
            Err(e) => return format!("Error adding branch: {e}"),
        };

        let branch = match self
            .blocking(move |handler| {
                crate::project_commands::add_project_branch_impl(
                    &handler.store,
                    &handler.project_id,
                    request,
                )
            })
            .await
            .and_then(|branch| branch)
        {
            Ok(branch) => branch,
            Err(e) => return format!("Error adding branch: {e}"),
        };

        let setup = self.set_up_added_branch(&branch, "add_repo_branch").await;
        added_branch_reply(&repo, &branch, &setup)
    }
}

#[cfg(test)]
mod tests;
