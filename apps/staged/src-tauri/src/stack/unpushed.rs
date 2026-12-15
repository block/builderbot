//! Whether a stack parent has commits that origin lacks.
//!
//! A branch's base is a branch on origin. What is stacked on a project
//! branch starts from `origin/<parent>` and is compared against it, on
//! GitHub too, so a parent's unpushed commits are missing from everything
//! above it. Adding a branch on top and creating a stacked pull request
//! both ask this first.

use std::path::Path;

use crate::git::{self, GitError};
use crate::store;

/// Whether `parent` has commits that are not on origin, or is not on origin
/// at all. `worktree` is the path of its worktree, when it has one, and
/// `name_on_origin` the branch it pushes to.
///
/// Not asked, and answered "no", of a parent with no checkout here to push
/// from (no worktree yet, or a workspace's), nor of one whose pull request
/// is merged: its branch on origin may be gone, and pushing it again is not
/// the remedy.
///
/// Up to two bounded git reads in the parent's worktree. They compare
/// against the clone's remote-tracking ref and fetch nothing.
pub(crate) fn parent_has_unpushed_commits(
    parent: &store::Branch,
    worktree: Option<&str>,
    name_on_origin: &str,
) -> Result<bool, GitError> {
    if parent.branch_type == store::BranchType::Remote
        || parent.pr_state.as_deref() == Some("MERGED")
    {
        return Ok(false);
    }
    let Some(worktree) = worktree.map(Path::new).filter(|w| w.exists()) else {
        return Ok(false);
    };
    git::has_unpushed_commits(worktree, name_on_origin)
}
