//! A project's stacks, for the surfaces that describe them in words: the
//! project information a repo session and a project session are given, and
//! the reply of the tool that adds a branch.
//!
//! The relation is the one the branch list shows
//! ([`resolve_stack`](super::resolve_stack)). [`ProjectStacks`] reads it
//! once for a project and answers, per branch, what it is stacked on and
//! what is stacked on it. The wording is each surface's own. What they
//! share is here: how a branch's pull request is named beside it.

use std::collections::HashMap;

use super::inputs::{listed_project_branches, project_stack_links, stored_default_branches};
use super::{bare, StackLink};
use crate::store::{self, Store};

/// A project's branches with the stack link of each.
#[derive(Debug, Default)]
pub(crate) struct ProjectStacks {
    /// In the order the project view shows them (`StackLink::position`).
    branches: Vec<store::Branch>,
    links: HashMap<String, StackLink>,
}

/// What a branch is stacked on.
#[derive(Debug, Clone, Copy)]
pub(crate) enum StackedOn<'a> {
    /// A branch of the project.
    ProjectBranch {
        branch: &'a store::Branch,
        /// Its name on origin, which is the base of the branch on top of
        /// it. It differs from `branch.branch_name` for a checkout under a
        /// de-duplicated name.
        name_on_origin: &'a str,
    },
    /// A branch the project does not have, by its name on origin.
    Outside(&'a str),
}

/// A branch's place in a stack. Only a branch that is in one has a place:
/// it is stacked on something, or something is stacked on it.
#[derive(Debug)]
pub(crate) struct StackPlace<'a> {
    pub on: Option<StackedOn<'a>>,
    /// The branches stacked directly on this one, oldest first.
    pub above: Vec<&'a store::Branch>,
}

impl ProjectStacks {
    /// Read the project's branches and resolve their stacks.
    ///
    /// Store reads, plus `git config` reads in a project that has several
    /// branches of one repository with different bases (see
    /// [`super::inputs`]), so this is not for a runtime worker.
    pub(crate) fn read(store: &Store, project_id: &str) -> Result<Self, String> {
        let listed = listed_project_branches(store, project_id)?;
        let links =
            project_stack_links(store, project_id, &listed, &stored_default_branches(store))?;
        let branches = listed.into_iter().map(|(branch, _)| branch).collect();
        Ok(Self::resolved(branches, links))
    }

    /// [`Self::read`], or the project's branches with no stacks when the
    /// stacks cannot be read. The failure is logged. It costs a prompt its
    /// stack lines and the stack order, and not the branches themselves,
    /// which are then oldest first as the store lists them.
    pub(crate) fn read_or_unstacked(store: &Store, project_id: &str) -> Self {
        Self::read(store, project_id).unwrap_or_else(|error| {
            log::warn!("Could not read project {project_id}'s stacks for prompt context: {error}");
            let branches = store
                .list_branches_for_project(project_id)
                .unwrap_or_default();
            Self::resolved(branches, HashMap::new())
        })
    }

    fn resolved(mut branches: Vec<store::Branch>, links: HashMap<String, StackLink>) -> Self {
        // Stable, so branches with no link keep the order they came in.
        branches.sort_by_key(|branch| links.get(&branch.id).map_or(u32::MAX, |link| link.position));
        Self { branches, links }
    }

    /// Every branch of the project, in the order the project view shows
    /// them: each stack one block with a branch after the one it is stacked
    /// on, and blocks newest first.
    pub(crate) fn branches(&self) -> &[store::Branch] {
        &self.branches
    }

    /// Whether any branch of the project is in a stack.
    pub(crate) fn any(&self) -> bool {
        self.links
            .values()
            .any(|link| link.parent_branch_id.is_some() || link.external_base.is_some())
    }

    /// `branch_id`'s place in a stack, or `None` for a branch that is in
    /// none: one based on its repository's default branch with nothing
    /// stacked on it, or one the project does not list.
    pub(crate) fn place(&self, branch_id: &str) -> Option<StackPlace<'_>> {
        let branch = self.branch(branch_id)?;
        let link = self.links.get(branch_id)?;
        let on = match self.parent(branch_id) {
            Some(parent) => Some(StackedOn::ProjectBranch {
                branch: parent,
                name_on_origin: bare(&branch.base_branch),
            }),
            None => link
                .external_base
                .as_ref()
                .map(|_| StackedOn::Outside(bare(&branch.base_branch))),
        };
        // In stack order, where the children of one parent run oldest first.
        let above: Vec<_> = self
            .branches
            .iter()
            .filter(|other| {
                self.links
                    .get(&other.id)
                    .is_some_and(|link| link.parent_branch_id.as_deref() == Some(branch_id))
            })
            .collect();
        (on.is_some() || !above.is_empty()).then_some(StackPlace { on, above })
    }

    /// The project branches under `branch_id` in its stack, from the bottom
    /// up; the last is the one it is stacked on. Empty for a branch stacked
    /// on no project branch.
    pub(crate) fn below(&self, branch_id: &str) -> Vec<&store::Branch> {
        // The links have no loops (`resolve_stack` breaks them); the walk
        // is bounded all the same.
        let mut below = Vec::new();
        let mut at = branch_id;
        for _ in 0..=self.links.len() {
            let Some(parent) = self.parent(at) else {
                break;
            };
            below.push(parent);
            at = &parent.id;
        }
        below.reverse();
        below
    }

    fn branch(&self, branch_id: &str) -> Option<&store::Branch> {
        self.branches.iter().find(|branch| branch.id == branch_id)
    }

    fn parent(&self, branch_id: &str) -> Option<&store::Branch> {
        let parent_id = self.links.get(branch_id)?.parent_branch_id.as_deref()?;
        self.branch(parent_id)
    }
}

/// Whether the branch's pull request is known to be merged.
pub(crate) fn pull_request_is_merged(branch: &store::Branch) -> bool {
    pull_request_state(branch) == Some("merged")
}

/// The state of the branch's pull request in a word, when it has been
/// fetched: `open`, `draft`, `merged` or `closed`.
fn pull_request_state(branch: &store::Branch) -> Option<&'static str> {
    let state = branch.pr_state.as_deref()?;
    if state.eq_ignore_ascii_case("MERGED") {
        Some("merged")
    } else if state.eq_ignore_ascii_case("CLOSED") {
        Some("closed")
    } else if state.eq_ignore_ascii_case("OPEN") {
        Some(if branch.pr_draft == Some(true) {
            "draft"
        } else {
            "open"
        })
    } else {
        None
    }
}

/// The branch's pull request with its state, as `PR #101, open`, or
/// `PR #101` while the state has not been fetched. `None` for a branch
/// with no pull request.
pub(crate) fn pull_request_label(branch: &store::Branch) -> Option<String> {
    let number = branch.pr_number?;
    Some(match pull_request_state(branch) {
        Some(state) => format!("PR #{number}, {state}"),
        None => format!("PR #{number}"),
    })
}

/// A branch named in a sentence with its pull request after it: `` `feat-a`
/// (PR #101, open) ``, or `` `feat-a` `` for one with no pull request.
/// `name` is the name the sentence uses for the branch.
pub(crate) fn named_with_pull_request(name: &str, branch: &store::Branch) -> String {
    match pull_request_label(branch) {
        Some(pull_request) => format!("`{name}` ({pull_request})"),
        None => format!("`{name}`"),
    }
}

#[cfg(test)]
mod tests;
