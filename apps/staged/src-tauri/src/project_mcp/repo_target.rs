//! Which repo row and which branch a tool call is about.
//!
//! A project session names a repository the way the project lists it:
//! `repo` (the GitHub slug) and `subpath`. That names one repo row. A row
//! can hold several branches, so a branch of it is named too, by the name
//! it has in the project.
//!
//! The branch is optional while the row has one branch, which is then the
//! one meant. With several and none named the call is refused with the
//! names, oldest first. Picking one of them instead (the oldest, say)
//! would put a commit session on a branch the caller did not choose, and
//! that costs more than a second call.

use crate::store::{Branch, ProjectLocation, ProjectRepo, Store};

/// The repo row and the branch on it that a `start_repo_session` call
/// names.
#[derive(Debug)]
pub(super) struct ResolvedRepoTarget {
    pub(super) repo: ProjectRepo,
    pub(super) branch: Branch,
}

/// A repo row as the tools' messages name it: the slug, with the subpath
/// when the row has one.
pub(super) fn repo_label(repo: &ProjectRepo) -> String {
    match repo.subpath.as_deref() {
        Some(subpath) => format!("{} (subpath: {subpath})", repo.github_repo),
        None => repo.github_repo.clone(),
    }
}

/// Branch names as a message lists them: each in backticks, in the order
/// given.
fn name_list(branches: &[Branch]) -> String {
    branches
        .iter()
        .map(|branch| format!("`{}`", branch.branch_name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The project's repo row for `repo_slug` + `subpath`. Both must match the
/// row exactly, as the project lists it.
pub(super) fn find_project_repo(
    store: &Store,
    project_id: &str,
    repo_slug: &str,
    subpath: Option<&str>,
) -> Result<ProjectRepo, String> {
    let repos = store
        .list_project_repos(project_id)
        .map_err(|e| format!("Error listing repos: {e}"))?;
    repos
        .iter()
        .find(|r| r.github_repo == repo_slug && r.subpath.as_deref() == subpath)
        .cloned()
        .ok_or_else(|| {
            let available = repos.iter().map(repo_label).collect::<Vec<_>>().join(", ");
            format!(
                "Repository '{}' with subpath {:?} not found in project. Available repos: {}",
                repo_slug, subpath, available
            )
        })
}

/// The branches on a repo row, oldest first.
pub(super) fn branches_of_repo(store: &Store, repo: &ProjectRepo) -> Result<Vec<Branch>, String> {
    // The store lists a project's branches oldest first.
    Ok(store
        .list_branches_for_project(&repo.project_id)
        .map_err(|e| format!("Error listing branches: {e}"))?
        .into_iter()
        .filter(|b| b.project_repo_id.as_deref() == Some(repo.id.as_str()))
        .collect())
}

/// The repo row and branch a call names, once the branch is known to have
/// somewhere to run.
///
/// `branch` is the branch's name in the project; blank is the same as not
/// given. The refusals:
///
/// - no repo row for `repo_slug` + `subpath`;
/// - a row with no branch;
/// - a row with several branches and none named: the message lists them;
/// - a name no branch on the row has: the message lists the ones it has;
/// - a local branch whose worktree is not there yet.
pub(super) fn resolve_repo_target(
    store: &Store,
    project_id: &str,
    repo_slug: &str,
    subpath: Option<&str>,
    branch: Option<&str>,
) -> Result<ResolvedRepoTarget, String> {
    let repo = find_project_repo(store, project_id, repo_slug, subpath)?;
    let mut branches = branches_of_repo(store, &repo)?;
    if branches.is_empty() {
        return Err(format!(
            "No branch found for repo '{}'. Ensure the repo has been fully set up via add_project_repo before starting a session.",
            repo.github_repo
        ));
    }

    let asked = branch.map(str::trim).filter(|name| !name.is_empty());
    let branch = match asked {
        Some(name) => {
            let found = branches.iter().position(|b| b.branch_name == name);
            match found {
                Some(index) => branches.swap_remove(index),
                None => {
                    return Err(format!(
                        "Branch '{name}' not found for repository '{}' in this project. Its \
                         branches here: {}. Pass one of these names as `branch`, or add the \
                         branch with add_repo_branch.",
                        repo_label(&repo),
                        name_list(&branches)
                    ));
                }
            }
        }
        None if branches.len() == 1 => branches.swap_remove(0),
        None => {
            return Err(format!(
                "Repository '{}' has several branches in this project: {}. Pass `branch` with \
                 the name of the one to work on.",
                repo_label(&repo),
                name_list(&branches)
            ));
        }
    };

    if branch.workspace_name.is_none() {
        let has_workdir = store
            .get_workdir_for_branch(&branch.id)
            .map_err(|e| format!("Error looking up worktree: {e}"))?
            .is_some();
        if !has_workdir {
            return Err(format!(
                "No worktree found for branch '{}' of repo '{}'. Ensure the branch has been \
                 fully set up via add_project_repo or add_repo_branch before starting a session.",
                branch.branch_name, repo.github_repo
            ));
        }
    }

    Ok(ResolvedRepoTarget { repo, branch })
}

/// What `add_project_repo` adds to `error`, the refusal of its add: the
/// [`attached_repo_hint`] when the add was refused because the project has
/// the repository already, and nothing for any other refusal.
///
/// An add can fail on an attached repository for another reason, such as a
/// project that is being transferred. `add_repo_branch` is refused for
/// that reason too, so pointing at it there would send the agent to a
/// second refusal.
pub(super) fn refused_add_hint(
    store: &Store,
    project_id: &str,
    github_repo: &str,
    subpath: Option<&str>,
    error: &str,
) -> Option<String> {
    if !crate::store::is_already_attached_refusal(error) {
        return None;
    }
    attached_repo_hint(store, project_id, github_repo, subpath)
}

/// What [`refused_add_hint`] says about a repository that is in the
/// project already: the branches it has there,
/// and the tool that adds another, or in a remote project that it cannot
/// have another. `None` when the project has no such repo row, so the
/// error stands as it is.
///
/// A missing subpath and a blank one are the same row, as they are to the
/// index that refuses the second attach.
fn attached_repo_hint(
    store: &Store,
    project_id: &str,
    github_repo: &str,
    subpath: Option<&str>,
) -> Option<String> {
    let key = |subpath: Option<&str>| subpath.map(str::trim).unwrap_or_default().to_string();
    let repo = store
        .list_project_repos(project_id)
        .ok()?
        .into_iter()
        .find(|r| r.github_repo == github_repo && key(r.subpath.as_deref()) == key(subpath))?;
    let branches = branches_of_repo(store, &repo).ok()?;
    let has = match branches.len() {
        0 => "It has no branch there yet.".to_string(),
        1 => format!("Its branch there is {}.", name_list(&branches)),
        _ => format!("Its branches there are {}.", name_list(&branches)),
    };
    // A remote project cannot take the second branch, so naming the tool
    // there would send the agent to another refusal.
    let remote = store
        .get_project(project_id)
        .ok()
        .flatten()
        .is_some_and(|project| project.location == ProjectLocation::Remote);
    if remote {
        return Some(format!(
            "{has} This is a remote project, where a workspace has one checkout per \
             repository, so '{}' cannot have another branch here.",
            repo_label(&repo)
        ));
    }
    Some(format!(
        "{has} To work on another branch of '{}', add it with add_repo_branch; \
         add_project_repo only attaches a repository the project does not have.",
        repo_label(&repo)
    ))
}

#[cfg(test)]
mod tests;
