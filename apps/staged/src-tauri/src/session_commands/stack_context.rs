//! What agents are told about a project's stacks, in the two project
//! information blocks.
//!
//! A stacked branch is based on another branch instead of its repository's
//! default branch. Without being told, a repo session on one compares
//! against the default branch, may rebase onto it, and may "fix" code that
//! is the work of the branch underneath. A project session cannot plan
//! work in the order the branches depend on each other.
//!
//! - **A repo session** ([`repo_session_lines`]) is told what its branch is
//!   stacked on, with that branch's pull request and what it targets, and
//!   which branches are stacked on its own.
//! - **A project session** ([`PROJECT_SESSION_NOTICE`],
//!   [`project_session_branch_line`]) is told what a stack is, once, and
//!   under each branch in one: what it is stacked on, its base, its pull
//!   request, and what is stacked on it.
//!
//! A branch that is in no stack adds nothing to either block, and a project
//! with no stacks reads as it did before stacks.
//!
//! The two blocks name a parent differently. A repo session works with
//! git, so it is given the name on origin, which is its base. A project
//! session addresses branches by their name in the project, which is what
//! `start_repo_session` takes.

use crate::git;
use crate::stack::bare;
use crate::stack::describe::{
    named_with_pull_request, pull_request_is_merged, pull_request_label, ProjectStacks, StackedOn,
};
use crate::store;

/// What a project session is told once, when its project has a stack.
pub(super) const PROJECT_SESSION_NOTICE: &str = "Some branches in this project are stacked. A \
stacked branch is based on another branch instead of its repository's default branch, and its \
diff and pull request are read against that branch as it is on origin. Each repository's \
branches are listed below in stack order, a branch after the one it is stacked on, and each \
branch in a stack says what it is stacked on. Plan work on a stack from the bottom up: a branch \
gets the new commits of the branch under it only when it is restacked, which the user does in \
the Staged app once that branch is pushed. A repo session must not rebase a stacked branch onto \
another branch or change its base.";

/// The lines a repo session's project information gains for `branch`:
/// none for a branch that is in no stack.
pub(super) fn repo_session_lines(stacks: &ProjectStacks, branch: &store::Branch) -> Vec<String> {
    let Some(place) = stacks.place(&branch.id) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    match place.on {
        Some(StackedOn::ProjectBranch {
            branch: parent,
            name_on_origin: name,
        }) => {
            let parent_base = bare(&parent.base_branch);
            let targets = if parent_base.is_empty() {
                String::new()
            } else {
                format!(", which targets `{parent_base}`")
            };
            // A checkout under a de-duplicated name: the sibling list above
            // names it by that name.
            let known_as = if parent.branch_name == name {
                String::new()
            } else {
                format!(
                    " In this project that branch is named `{}`.",
                    parent.branch_name
                )
            };
            lines.push(format!(
                "This branch is stacked on {}{targets}: its base is `origin/{name}`, not the \
                 repository's default branch.{known_as}",
                named_with_pull_request(name, parent)
            ));
            lines.push(compare_against(name));
            if pull_request_is_merged(parent) {
                let onto = if parent_base.is_empty() {
                    String::new()
                } else {
                    format!(" onto `{parent_base}`")
                };
                lines.push(format!(
                    "`{name}` has been merged, so this branch is due to be retargeted{onto} and \
                     restacked. That is done in the Staged app: leave it to the user."
                ));
            }
        }
        Some(StackedOn::Outside(name)) => {
            lines.push(format!(
                "This branch is stacked on `{name}`, a branch this project does not have: its \
                 base is `origin/{name}`, not the repository's default branch."
            ));
            lines.push(compare_against(name));
        }
        None => {}
    }
    if !place.above.is_empty() {
        lines.push(format!(
            "Stacked on this branch: {}. They are read against this branch as it is on origin. \
             Rewriting commits this branch has already pushed (an amend, a rebase or a squash) \
             leaves them carrying the old commits until they are restacked, so do not rewrite \
             pushed commits unless the user explicitly asks.",
            named_branches(&place.above)
        ));
    }
    lines
}

fn compare_against(name: &str) -> String {
    format!(
        "Its diff, its pull request and its reviews are read against `origin/{name}`, so compare \
         against that. What `{name}` changes is that branch's work and not this one's. Do not \
         rebase this branch onto another branch or change its base unless the user explicitly \
         asks."
    )
}

/// The line under a branch's heading in a project session's project
/// information: `None` for a branch that is in no stack.
pub(super) fn project_session_branch_line(
    stacks: &ProjectStacks,
    branch: &store::Branch,
) -> Option<String> {
    let place = stacks.place(&branch.id)?;
    let mut parts = Vec::new();
    match place.on {
        Some(StackedOn::ProjectBranch { branch: parent, .. }) => parts.push(format!(
            "Stacked on {}.",
            named_with_pull_request(&parent.branch_name, parent)
        )),
        Some(StackedOn::Outside(name)) => parts.push(format!(
            "Stacked on `{name}`, a branch this project does not have."
        )),
        None => {}
    }
    parts.push(format!(
        "Base: `{}`.",
        git::origin_ref_for_branch(&branch.base_branch)
    ));
    parts.push(match pull_request_label(branch) {
        Some(pull_request) => format!("Its pull request is {pull_request}."),
        None => "It has no pull request.".to_string(),
    });
    if !place.above.is_empty() {
        parts.push(format!("Stacked on it: {}.", named_branches(&place.above)));
    }
    Some(parts.join(" "))
}

/// Branches by their name in the project, each with its pull request.
fn named_branches(branches: &[&store::Branch]) -> String {
    branches
        .iter()
        .map(|branch| named_with_pull_request(&branch.branch_name, branch))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests;
