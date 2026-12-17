//! A branch is not added on top of a project branch that has commits origin
//! lacks.
//!
//! A branch's base is a branch on origin: its worktree starts from
//! `origin/<base>`, and its diff, rebase and review are read against it. So
//! a branch added on a parent with unpushed commits would start without
//! them, and on a parent that was never pushed its worktree could not be
//! made at all. The parent is pushed first, and the add is refused until it
//! is.

use crate::stack::inputs::{listed_project_branches, parent_of_new_branch, NewBranch};
use crate::stack::unpushed::parent_has_unpushed_commits;
use crate::store::Store;

/// Refuse `new` when the project branch it would be stacked on has commits
/// that are not on origin, or is not on origin at all.
///
/// The parent is the one the stack resolver gives the new branch: a branch
/// of the project, in the same GitHub repository, whose name on origin is
/// the new branch's base. With no such branch there is nothing to ask.
///
/// Which parents are asked, and how, is
/// [`parent_has_unpushed_commits`]. Should a base that is not asked about
/// not be on origin, the worktree setup says so.
pub(super) fn refuse_unpushed_parent(
    store: &Store,
    project_id: &str,
    new: &NewBranch<'_>,
) -> Result<(), String> {
    let branches = listed_project_branches(store, project_id)?;
    let Some((index, name_on_origin)) = parent_of_new_branch(store, project_id, &branches, new)?
    else {
        return Ok(());
    };
    let (parent, worktree) = &branches[index];
    let unpushed = parent_has_unpushed_commits(parent, worktree.as_deref(), &name_on_origin)
        .map_err(|error| {
            format!(
                "Could not tell whether '{}' is pushed, so no branch was added on top of it: {error}",
                parent.branch_name
            )
        })?;
    if unpushed {
        return Err(unpushed_parent_refusal(
            &parent.branch_name,
            &name_on_origin,
        ));
    }
    Ok(())
}

/// What a caller is told when the parent has to be pushed first.
fn unpushed_parent_refusal(parent: &str, name_on_origin: &str) -> String {
    format!(
        "Push '{parent}' first: it has commits that are not on origin, and a branch on top \
         of it starts from origin/{name_on_origin}. No branch was added."
    )
}

#[cfg(test)]
mod tests;
