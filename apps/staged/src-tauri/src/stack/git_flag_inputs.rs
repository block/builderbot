//! What a git state build is told about a branch's place in its project,
//! for the stack flags (`git::StackGitState`).
//!
//! Git cannot tell a stack parent from any other base, or a merged pull
//! request's head from any other commit. The store can say which base is a
//! parent, and which heads are worth looking for:
//!
//! - **Stacked.** The branch has a parent in the project or an outside one,
//!   by the link [`resolve_stack`](super::resolve_stack) gives it. A branch
//!   whose base is the repository's default branch is not, and its build
//!   reads nothing more than it did.
//! - **Merged parents.** The pull request heads of the project's other
//!   branches in the same repository whose pull request is merged and, by
//!   the rows, went into the branch this one is based on. That is a parent
//!   that was squash-merged or rebase-merged, after which this branch was
//!   retargeted onto the parent's base. By the rows, a pull request went
//!   into this branch's base in one of two ways:
//!   - directly: the merged branch's stored base is this branch's base;
//!   - by way of the branches it was stacked on: its stored base is a
//!     project branch whose own pull request is merged, and that one's
//!     base is this branch's base, or is again such a branch. With `main`
//!     <- `p` <- `q` <- `c`, `q` merged into `p` and `p` then merged into
//!     `main`, `c` ends up on `main` with the commits of both, and only
//!     `q`'s head is in its history: `p`'s is the commit `q`'s merge made.
//!
//!   The way stops at a branch the project does not have and at a branch
//!   whose pull request is not merged: what was merged into that branch
//!   has not reached its base. A pull request that was merged anywhere
//!   else is not a parent's. In particular one that was merged into this
//!   branch's own line, directly or through branches the project may not
//!   have, has its head here by design: those commits are this branch's.
//!   A branch the links say is stacked on this one is left out as well,
//!   whatever its base. And a branch that is its own base has no merged
//!   parents at all: it is the repository's default branch attached as a
//!   branch, or another trunk, and a pull request with its base was merged
//!   into it. The links do not say that, since such a branch is nobody's
//!   parent.
//!
//! # The heads are where to look, not the answer
//!
//! The list is read off stored bases and pull request states, and those do
//! not say what a merge did to the repository. With `main` <- `p` <- `q`
//! <- `c`, the rows are the same whether `q` was merged into `p` before
//! `p` was squash-merged into `main` or into the leftover `p` after it,
//! and `main` has `q`'s change only in the first order. No rule over the
//! rows can tell the two apart.
//!
//! So nothing is left behind, refused or flagged on the strength of this
//! list. It only bounds what git is asked about. A head on it counts as a
//! parent's when it is on the branch and git shows that the branch's base
//! already has the change of the commits up to it
//! (`git::restack::CLASSIFY_MERGED_HEAD` for the restack and the squash
//! guard, `git::stack_flags` for the card). A head the list wrongly names
//! is then kept, and a head it wrongly leaves out is kept too: the first
//! costs one merge in the object database, the second a conflict or a
//! duplicate in a rebase. Neither loses a commit.
//!
//! One thing can follow from a head on this list that git shows nothing
//! about, because merging it into the base conflicts: the squash is
//! refused until the branch is rebased, and the card says why. A head the
//! list wrongly names can end there too. It costs a rebase before the
//! squash, and no commit.
//!
//! [`ProjectStackFlags`] reads both once for a project. A branch whose
//! project has no other branch of its repository asks git for nothing.

use std::collections::{HashMap, HashSet};

use super::inputs::{
    branch_github_repos, listed_project_branches, project_stack, stored_default_branches,
    ProjectStack,
};
use super::{repo_key, StackLink};
use crate::git::{self, MergedParentHead, StackFlagsInputs, MAX_MERGED_PARENTS};
use crate::store::{self, Store};

/// The stack links and merged pull request heads of one project's branches.
#[derive(Debug, Default)]
pub(crate) struct ProjectStackFlags {
    links: HashMap<String, StackLink>,
    /// The branches that are their own base, by id.
    own_base: HashSet<String>,
    /// The repository and the base, as a bare name, of each branch that
    /// has a repository, by branch id.
    places: HashMap<String, BranchPlace>,
    /// The branches whose pull request is merged, by id, with a known head
    /// or without.
    merged_ids: HashSet<String>,
    /// The merged branches whose head is known, newest first.
    merged: Vec<MergedBranch>,
}

#[derive(Debug)]
struct BranchPlace {
    repo: String,
    base: String,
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
        let ProjectStack { links, own_base } =
            project_stack(store, project_id, &branches, &default_branches)?;
        let github_repos = branch_github_repos(store, project_id, &branches)?;

        let mut places = HashMap::new();
        let mut merged_ids = HashSet::new();
        let mut merged = Vec::new();
        for ((branch, _), github_repo) in branches.iter().zip(github_repos) {
            let Some(repo) = github_repo.as_deref().map(repo_key) else {
                continue;
            };
            let base = git::branch_name_without_origin(&branch.base_branch).to_string();
            if pr_is_merged(branch) {
                merged_ids.insert(branch.id.clone());
            }
            if let Some(head) = merged_head(branch) {
                merged.push(MergedBranch {
                    branch_id: branch.id.clone(),
                    repo: repo.clone(),
                    created_at: branch.created_at,
                    head,
                });
            }
            places.insert(branch.id.clone(), BranchPlace { repo, base });
        }
        // Newest first, so the cap keeps the branches most likely to matter.
        merged.sort_by(|a, b| {
            (b.created_at, b.branch_id.as_str()).cmp(&(a.created_at, a.branch_id.as_str()))
        });
        Ok(Self {
            links,
            own_base,
            places,
            merged_ids,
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
        let merged_parents = match self.places.get(branch_id) {
            // Everything merged into this branch's base was merged into
            // this branch.
            Some(_) if self.own_base.contains(branch_id) => Vec::new(),
            Some(place) => self
                .merged
                .iter()
                .filter(|merged| merged.branch_id != branch_id && merged.repo == place.repo)
                // Merged into the branch this one is based on, directly or
                // by way of the branches it was stacked on. The cap counts
                // only these.
                .filter(|merged| self.went_into(&merged.branch_id, &place.base))
                // Not a branch stacked on this one, whose pull request
                // went into this branch whatever base it has now.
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

    /// Whether the merged pull request of `merged_id` went into the branch
    /// named `base`: its branch's stored base is `base`, or is a project
    /// branch whose own pull request is merged and went into `base` the
    /// same way.
    ///
    /// The project branch a base names is the parent the links give, so it
    /// is in the same repository and matched by its name on origin. The
    /// walk ends at a branch with no parent in the project and at a parent
    /// whose pull request is not merged. The links have no loops, and the
    /// walk is bounded all the same.
    fn went_into(&self, merged_id: &str, base: &str) -> bool {
        let mut at = merged_id;
        for _ in 0..=self.links.len() {
            match self.places.get(at) {
                Some(place) if place.base == base => return true,
                Some(_) => {}
                None => return false,
            }
            match self
                .links
                .get(at)
                .and_then(|link| link.parent_branch_id.as_deref())
            {
                Some(parent) if self.merged_ids.contains(parent) => at = parent,
                _ => return false,
            }
        }
        false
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

/// Whether GitHub last reported the branch's pull request as merged.
fn pr_is_merged(branch: &store::Branch) -> bool {
    branch
        .pr_state
        .as_deref()
        .is_some_and(|state| state.eq_ignore_ascii_case("MERGED"))
}

/// The head of the branch's pull request, when that pull request is merged.
fn merged_head(branch: &store::Branch) -> Option<MergedParentHead> {
    if !pr_is_merged(branch) {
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
