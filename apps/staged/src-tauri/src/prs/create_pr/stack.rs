//! A stacked branch's pull request: what is checked before one is created,
//! and what the agent that writes it is told.
//!
//! A stacked branch is based on another branch, so its pull request targets
//! that branch and not the repository's default branch. The pipeline
//! already passes the branch's base to `gh pr create --base`. Two things
//! were missing:
//!
//! - **A check of the parent**, before anything is pushed. A parent whose
//!   pull request is merged is finished: a pull request onto it goes
//!   nowhere, and the branch is retargeted and restacked first. A parent
//!   with commits origin lacks gives a pull request that shows them as this
//!   branch's changes, and one that was never pushed is no base at all.
//! - **The stack, for the agent.** It writes the title and body from the
//!   branch's commits and was not told that the base is another branch's
//!   work in progress.
//!
//! A branch that is stacked on nothing gets neither: [`PrStack::read`]
//! answers `None`, and its steps and prompts are the ones every branch had
//! before stacks.

use std::collections::HashMap;

use crate::stack::inputs::{
    listed_project_branches, project_stack_links, stored_default_branches, ListedBranch,
};
use crate::stack::unpushed::parent_has_unpushed_commits;
use crate::stack::{bare, StackLink};
use crate::store::{self, Store};

/// The stack under a branch whose pull request is being created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrStack {
    /// The branches under this one, from the bottom of the stack. The last
    /// is the branch's base. Never empty.
    below: Vec<StackedBelow>,
    /// The branch the bottom of the stack is based on, when the bottom is a
    /// project branch.
    bottom_base: Option<String>,
}

/// A branch another one is stacked on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StackedBelow {
    /// Its name on origin, which is the base of the branch above it.
    name: String,
    /// Its pull request, when it has one that is not known to be merged or
    /// closed.
    pr_number: Option<u64>,
    /// It is a branch of the project. A branch the project does not have
    /// can only be the bottom of the stack.
    in_project: bool,
}

impl PrStack {
    /// The stack under `branch`, or `None` for a branch that is stacked on
    /// nothing. An `Err` is why a pull request is not created yet, in words
    /// for the user:
    ///
    /// - the branch it is stacked on has a merged pull request;
    /// - that branch has commits origin lacks, or is not on origin
    ///   (`stack::unpushed`, which also says which parents are asked).
    ///
    /// The stack is the one the branch list shows (`stack::resolve_stack`).
    /// Reading it can spawn git for a branch's name on origin, and the
    /// pushed check is up to two more git reads, so this is not for a
    /// runtime worker.
    pub(crate) fn read(store: &Store, branch: &store::Branch) -> Result<Option<Self>, String> {
        let branches = listed_project_branches(store, &branch.project_id)?;
        let default_branches = stored_default_branches(store);
        let links = project_stack_links(store, &branch.project_id, &branches, &default_branches)?;
        let Some(link) = links.get(&branch.id) else {
            return Ok(None);
        };
        if let Some((parent, worktree)) = project_branch(&branches, link) {
            refuse_unready_parent(branch, parent, worktree.as_deref())?;
        }
        Ok(Self::resolve(branch, &branches, &links))
    }

    /// The stack under `branch` by the project's links, with no check of
    /// the parent.
    fn resolve(
        branch: &store::Branch,
        branches: &[ListedBranch],
        links: &HashMap<String, StackLink>,
    ) -> Option<Self> {
        // From the branch down. The links have no loops (`resolve_stack`
        // breaks them); the walk is bounded all the same.
        let mut below = Vec::new();
        let mut bottom_base = None;
        let mut at = branch;
        for _ in 0..=links.len() {
            let Some(link) = links.get(&at.id) else {
                break;
            };
            let base = bare(&at.base_branch).to_string();
            match project_branch(branches, link) {
                Some((parent, _)) => {
                    below.push(StackedBelow {
                        name: base,
                        pr_number: open_pr_number(parent),
                        in_project: true,
                    });
                    at = parent;
                }
                None => {
                    if link.external_base.is_some() {
                        below.push(StackedBelow {
                            name: base,
                            pr_number: None,
                            in_project: false,
                        });
                    } else {
                        bottom_base = Some(base);
                    }
                    break;
                }
            }
        }
        if below.is_empty() {
            return None;
        }
        below.reverse();
        Some(Self { below, bottom_base })
    }

    /// What the agent that creates the pull request is told about the
    /// stack, as requirements that follow the ones every pull request gets.
    /// Each starts on a new line, so a branch with no stack adds nothing.
    pub(super) fn prompt_requirements(&self) -> String {
        let Some(parent) = self.below.last() else {
            return String::new();
        };
        let name = &parent.name;
        let stacked_on = match (parent.pr_number, parent.in_project) {
            (Some(pr), _) => format!("`{name}` (PR #{pr})"),
            (None, true) => format!("`{name}`, which has no open pull request"),
            (None, false) => format!("`{name}`, a branch this project does not have"),
        };
        let first_line = match parent.pr_number {
            Some(pr) => format!("the line `Stacked on #{pr}`"),
            None => format!("a line that says it is stacked on `{name}`"),
        };
        format!(
            "\n- This branch is stacked on {stacked_on}. {position} The base of this pull request is `{name}`, not the repository's default branch: keep `--base {name}`, and do not retarget the pull request or rebase the branch onto another branch.\
             \n- Describe only this branch's own changes, the ones `{name}` does not have. Begin the PR body with {first_line}.",
            position = self.position_sentence(),
        )
    }

    /// The stack from the bottom, ending at this branch.
    fn position_sentence(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(self.below.len() + 2);
        if let Some(bottom_base) = &self.bottom_base {
            parts.push(format!("`{bottom_base}`"));
        }
        for branch in &self.below {
            parts.push(match branch.pr_number {
                Some(pr) => format!("`{}` (PR #{pr})", branch.name),
                None => format!("`{}`", branch.name),
            });
        }
        parts.push("then this branch".to_string());
        format!("The stack, from the bottom: {}.", parts.join(", "))
    }
}

/// The project branch `link` names as its parent, with its worktree's path.
fn project_branch<'a>(branches: &'a [ListedBranch], link: &StackLink) -> Option<&'a ListedBranch> {
    let parent_id = link.parent_branch_id.as_deref()?;
    branches.iter().find(|(branch, _)| branch.id == parent_id)
}

fn pr_state_is(branch: &store::Branch, state: &str) -> bool {
    branch
        .pr_state
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case(state))
}

/// The branch's pull request, when it may be open: one that is not known to
/// be merged or closed. One whose state has not been fetched yet counts.
fn open_pr_number(branch: &store::Branch) -> Option<u64> {
    if pr_state_is(branch, "MERGED") || pr_state_is(branch, "CLOSED") {
        return None;
    }
    branch.pr_number
}

/// Refuse a pull request for `branch` while `parent`, the project branch it
/// is stacked on, is merged or has commits origin lacks.
fn refuse_unready_parent(
    branch: &store::Branch,
    parent: &store::Branch,
    worktree: Option<&str>,
) -> Result<(), String> {
    let parent_name = bare(&branch.base_branch);
    if pr_state_is(parent, "MERGED") {
        return Err(merged_parent_refusal(branch, parent, parent_name));
    }
    let unpushed = parent_has_unpushed_commits(parent, worktree, parent_name).map_err(|error| {
        format!(
            "Could not tell whether '{}' is pushed, so no pull request was created for '{}': {error}",
            parent.branch_name, branch.branch_name
        )
    })?;
    if unpushed {
        return Err(unpushed_parent_refusal(branch, parent, parent_name));
    }
    Ok(())
}

fn merged_parent_refusal(
    branch: &store::Branch,
    parent: &store::Branch,
    parent_name: &str,
) -> String {
    let pr = match parent.pr_number {
        Some(pr) => format!(" (PR #{pr})"),
        None => String::new(),
    };
    let parent_base = bare(&parent.base_branch);
    format!(
        "Retarget and restack first: '{}' is based on '{parent_name}'{pr}, which has been \
         merged. Change this branch's base to '{parent_base}' and restack it, then create \
         the pull request. No pull request was created.",
        branch.branch_name
    )
}

fn unpushed_parent_refusal(
    branch: &store::Branch,
    parent: &store::Branch,
    parent_name: &str,
) -> String {
    format!(
        "Push '{}' first: it has commits that are not on origin, and a pull request for '{}' \
         is compared against origin/{parent_name}. No pull request was created.",
        parent.branch_name, branch.branch_name
    )
}
