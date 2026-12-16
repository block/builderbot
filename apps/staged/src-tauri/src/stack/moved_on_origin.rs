//! A branch that Staged moved on origin has the branches stacked on it read
//! again.
//!
//! A stacked branch is compared against `origin/<parent>`: its commit list,
//! its "behind parent" and "parent rewritten" chips and its Restack control
//! all come from where the parent is on origin. So a push of the parent
//! changes what the cards above it should show, without one row of theirs
//! being written. Every refresh that follows a push was addressed to the
//! pushed branch alone (its timeline, its git state, its pull request
//! status), so a branch stacked on it kept the state it had until
//! something else made its card read again: a reload, or the desktop
//! window being focused.
//!
//! The local remote-tracking ref is already right when the push ends. In a
//! local project the branches of one repository are worktrees of one clone,
//! and `git push origin` moves `refs/remotes/origin/<parent>` there. What
//! was missing is the word to the cards.
//!
//! That word is the store's change feed. [`StoreChange::Branch`] stands for
//! "a branch or anything on its timeline changed", and it reaches every
//! desktop window and every web client as `branch-changed`, where it drops
//! the branch's cached timeline and diffs and makes its card load the
//! timeline again. It is the event a client already acts on, so the cards
//! follow in the desktop app and in the browser alike, whichever of them
//! started the push.

use crate::store::{Store, StoreChange};

use super::describe::ProjectStacks;

/// Announce a change to each branch stacked directly on `branch_id`, which
/// Staged has just moved on origin. Returns the ids announced, oldest
/// first.
///
/// Directly, because a branch further up is compared against its own
/// parent, which did not move. A branch nothing is stacked on announces
/// nothing, which is every branch of a project without stacks.
///
/// Only the pushed branch's own project is read. A branch of another
/// project that is based on this one is not announced, though a second
/// local project on the same repository shares the clone and so has the
/// moved `origin/` ref: there the base is a branch from outside the
/// project, not a stack parent. Its card follows its own refresh.
///
/// Blocking: store reads, plus the `git config` reads of
/// [`ProjectStacks::read`] in a project with several branches of one
/// repository. A failed read is logged and announces nothing: the cards
/// then catch up as they did before, on their next load.
pub(crate) fn announce_branches_stacked_on(store: &Store, branch_id: &str) -> Vec<String> {
    let branch = match store.get_branch(branch_id) {
        Ok(Some(branch)) => branch,
        Ok(None) => return Vec::new(),
        Err(error) => {
            log::warn!(
                "Could not read branch {branch_id} to refresh what is stacked on it: {error}"
            );
            return Vec::new();
        }
    };
    let stacks = match ProjectStacks::read(store, &branch.project_id) {
        Ok(stacks) => stacks,
        Err(error) => {
            log::warn!(
                "Could not read project {}'s stacks to refresh what is stacked on {branch_id}: {error}",
                branch.project_id
            );
            return Vec::new();
        }
    };
    let Some(place) = stacks.place(branch_id) else {
        return Vec::new();
    };
    let above: Vec<String> = place.above.iter().map(|child| child.id.clone()).collect();
    for child_id in &above {
        store.publish(StoreChange::Branch {
            branch_id: child_id.clone(),
            project_id: Some(branch.project_id.clone()),
        });
    }
    if !above.is_empty() {
        log::info!(
            "Branch {branch_id} moved on origin: {} branch(es) stacked on it are read again",
            above.len()
        );
    }
    above
}

#[cfg(test)]
mod tests;
