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

/// How a checkout that [`parent_has_unpushed_commits`] answered "yes" for
/// stands against its branch on origin. The refusal is the same for all
/// three, but what its owner has to do first is not, so the words differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unpushed {
    /// The clone has no `origin/<name>`: the branch was never pushed. It
    /// need not have a commit of its own, so "has commits that are not on
    /// origin" is not the thing to say of it.
    NotOnOrigin,
    /// Origin's branch is behind the checkout. A push brings it up.
    Ahead,
    /// Origin's branch also has commits the checkout lacks, as after a
    /// rewrite pushed from another clone. A push would need force and
    /// would replace them, so "push first" is the wrong advice.
    Diverged,
}

impl Unpushed {
    /// Read which it is in `worktree`, the checkout of a branch that pushes
    /// to `name_on_origin`. Up to two bounded reads against the clone's
    /// remote-tracking ref; nothing is fetched. A read that fails is taken
    /// as [`Unpushed::Ahead`], the words every refusal had before.
    pub(crate) fn read(worktree: &Path, name_on_origin: &str) -> Self {
        if !git::has_origin_branch(worktree, name_on_origin) {
            Self::NotOnOrigin
        } else if git::origin_has_commits_head_lacks(worktree, name_on_origin).unwrap_or(false) {
            Self::Diverged
        } else {
            Self::Ahead
        }
    }
}

/// What a refusal says first of a branch that has [`Unpushed::Diverged`]
/// from origin: what is the case, and what to do instead of a push.
pub(crate) fn diverged_from_origin(branch_name: &str, name_on_origin: &str) -> String {
    format!(
        "'{branch_name}' has diverged from origin: origin/{name_on_origin} has commits its \
         checkout lacks, so pushing it would need force and would replace them. Reset its \
         checkout to origin first, or force push it if the checkout is the one to keep."
    )
}
