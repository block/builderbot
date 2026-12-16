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
    /// remote-tracking ref; nothing is fetched. A read that fails, the
    /// first or the second, is taken as [`Unpushed::Ahead`], the words
    /// every refusal had before: only git's own answer that the ref is not
    /// there is [`Unpushed::NotOnOrigin`].
    pub(crate) fn read(worktree: &Path, name_on_origin: &str) -> Self {
        match git::has_origin_branch(worktree, name_on_origin) {
            Ok(false) => Self::NotOnOrigin,
            Ok(true)
                if git::origin_has_commits_head_lacks(worktree, name_on_origin)
                    .unwrap_or(false) =>
            {
                Self::Diverged
            }
            Ok(true) | Err(_) => Self::Ahead,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{TempDir, TempGitRepo};

    /// A checkout with one commit and `origin/<name>` at that commit for
    /// each of `on_origin`.
    fn checkout_with_origin_refs(on_origin: &[&str]) -> TempGitRepo {
        let repo = TempGitRepo::new();
        repo.write_file("a.txt", "a\n");
        repo.commit("base");
        for name in on_origin {
            repo.run_git(&["update-ref", &format!("refs/remotes/origin/{name}"), "HEAD"]);
        }
        repo
    }

    #[test]
    fn a_ref_origin_lacks_is_told_from_a_read_that_failed() {
        let repo = checkout_with_origin_refs(&["feat", "nested/deeper"]);
        assert!(git::has_origin_branch(repo.path(), "feat").unwrap());
        assert!(!git::has_origin_branch(repo.path(), "other").unwrap());
        // `origin/nested/deeper` is not `origin/nested`, nor is `origin/feat`
        // an `origin/fea`.
        assert!(!git::has_origin_branch(repo.path(), "nested").unwrap());
        assert!(!git::has_origin_branch(repo.path(), "fea").unwrap());
        assert!(git::has_origin_branch(repo.path(), "nested/deeper").unwrap());

        let not_a_repo = TempDir::new("not-a-repo");
        assert!(git::has_origin_branch(not_a_repo.path(), "feat").is_err());
    }

    /// A read that fails says nothing of origin, so the refusal keeps the
    /// words it had and does not say "it is not on origin" of a branch that
    /// may be there.
    #[test]
    fn a_failed_read_is_not_taken_for_a_branch_origin_lacks() {
        let not_a_repo = TempDir::new("not-a-repo");
        assert_eq!(Unpushed::read(not_a_repo.path(), "feat"), Unpushed::Ahead);

        let repo = checkout_with_origin_refs(&["feat"]);
        assert_eq!(Unpushed::read(repo.path(), "other"), Unpushed::NotOnOrigin);
        assert_eq!(Unpushed::read(repo.path(), "feat"), Unpushed::Ahead);
        repo.write_file("b.txt", "b\n");
        let moved = repo.commit("origin moves");
        repo.run_git(&["update-ref", "refs/remotes/origin/moved", &moved]);
        repo.run_git(&["reset", "-q", "--hard", "HEAD~1"]);
        assert_eq!(Unpushed::read(repo.path(), "moved"), Unpushed::Diverged);
    }
}
