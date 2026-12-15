//! What a git state build is told about a branch's place in its project,
//! for the stack flags (`git::StackGitState`).
//!
//! Git cannot tell a stack parent from any other base, or a merged pull
//! request's head from any other commit. The store can:
//!
//! - **Stacked.** The branch has a parent in the project or an outside one,
//!   by the link [`resolve_stack`](super::resolve_stack) gives it. A branch
//!   whose base is the repository's default branch is not, and its build
//!   reads nothing more than it did.
//! - **Merged parents.** The pull request heads of the project's other
//!   branches in the same repository whose pull request is merged. A branch
//!   stacked on this one, at any depth, is left out: its pull request was
//!   merged into this branch, so its head is here by design.
//!
//! [`ProjectStackFlags`] reads both once for a project. A branch whose
//! project has no other branch of its repository asks git for nothing.

use std::collections::HashMap;

use super::inputs::{
    branch_github_repos, listed_project_branches, project_stack_links, stored_default_branches,
};
use super::{repo_key, StackLink};
use crate::git::{MergedParentHead, StackFlagsInputs, MAX_MERGED_PARENTS};
use crate::store::{self, Store};

/// The stack links and merged pull request heads of one project's branches.
#[derive(Debug, Default)]
pub(crate) struct ProjectStackFlags {
    links: HashMap<String, StackLink>,
    /// The repository of each branch that has one, by branch id.
    repos: HashMap<String, String>,
    merged: Vec<MergedBranch>,
}

#[derive(Debug)]
struct MergedBranch {
    branch_id: String,
    repo: String,
    created_at: i64,
    head: MergedParentHead,
}

impl ProjectStackFlags {
    /// Read the project's branches. A failed read is logged and answers
    /// with no stacks, which costs the flags and not the timeline or the
    /// refresh that asked.
    pub(crate) fn read(store: &Store, project_id: &str) -> Self {
        Self::try_read(store, project_id).unwrap_or_else(|error| {
            log::warn!("Could not read project {project_id}'s stacks for the git flags: {error}");
            Self::default()
        })
    }

    fn try_read(store: &Store, project_id: &str) -> Result<Self, String> {
        let branches = listed_project_branches(store, project_id)?;
        let default_branches = stored_default_branches(store);
        let links = project_stack_links(store, project_id, &branches, &default_branches)?;
        let github_repos = branch_github_repos(store, project_id, &branches)?;

        let mut repos = HashMap::new();
        let mut merged = Vec::new();
        for ((branch, _), github_repo) in branches.iter().zip(github_repos) {
            let Some(repo) = github_repo.as_deref().map(repo_key) else {
                continue;
            };
            if let Some(head) = merged_head(branch) {
                merged.push(MergedBranch {
                    branch_id: branch.id.clone(),
                    repo: repo.clone(),
                    created_at: branch.created_at,
                    head,
                });
            }
            repos.insert(branch.id.clone(), repo);
        }
        // Newest first, so the cap keeps the branches most likely to matter.
        merged.sort_by(|a, b| {
            (b.created_at, b.branch_id.as_str()).cmp(&(a.created_at, a.branch_id.as_str()))
        });
        Ok(Self {
            links,
            repos,
            merged,
        })
    }

    /// What `branch_id`'s state build is told. A branch the project does
    /// not list gets the default, which asks for no flags.
    pub(crate) fn inputs_for(&self, branch_id: &str) -> StackFlagsInputs {
        let stacked = self
            .links
            .get(branch_id)
            .is_some_and(|link| link.parent_branch_id.is_some() || link.external_base.is_some());
        let merged_parents = match self.repos.get(branch_id) {
            Some(repo) => self
                .merged
                .iter()
                .filter(|merged| merged.branch_id != branch_id && &merged.repo == repo)
                .filter(|merged| !self.is_stacked_on(&merged.branch_id, branch_id))
                .take(MAX_MERGED_PARENTS)
                .map(|merged| merged.head.clone())
                .collect(),
            None => Vec::new(),
        };
        StackFlagsInputs {
            stacked,
            merged_parents,
        }
    }

    /// Whether `branch_id` is stacked on `ancestor_id`, directly or through
    /// other branches. The links have no loops (`resolve_stack` breaks
    /// them); the walk is bounded all the same.
    fn is_stacked_on(&self, branch_id: &str, ancestor_id: &str) -> bool {
        let mut at = branch_id;
        for _ in 0..=self.links.len() {
            match self
                .links
                .get(at)
                .and_then(|link| link.parent_branch_id.as_deref())
            {
                Some(parent) if parent == ancestor_id => return true,
                Some(parent) => at = parent,
                None => return false,
            }
        }
        false
    }
}

/// The head of the branch's pull request, when that pull request is merged.
fn merged_head(branch: &store::Branch) -> Option<MergedParentHead> {
    let merged = branch
        .pr_state
        .as_deref()
        .is_some_and(|state| state.eq_ignore_ascii_case("MERGED"));
    if !merged {
        return None;
    }
    Some(MergedParentHead {
        pr_number: branch.pr_number?,
        branch_name: branch.branch_name.clone(),
        head_sha: branch.pr_head_sha.clone()?,
    })
}

/// [`ProjectStackFlags::inputs_for`] for one branch, reading its project.
pub(crate) fn branch_stack_flags_inputs(store: &Store, branch: &store::Branch) -> StackFlagsInputs {
    ProjectStackFlags::read(store, &branch.project_id).inputs_for(&branch.id)
}

#[cfg(test)]
mod tests;
