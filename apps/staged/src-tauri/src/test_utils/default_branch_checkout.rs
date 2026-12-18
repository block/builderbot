//! A local checkout that says what its repository's default branch is.
//!
//! The stack resolver is told a repository's default branch only when a
//! local checkout of it confirms the stored one (`stack::default_branch`),
//! by the checkout's `origin/HEAD`. A test that expects a base to be
//! reported as an outside parent therefore needs a branch with a worktree.

use super::TempGitRepo;
use crate::store::{Branch, Store, Workdir};

/// A scratch repository with one commit whose `origin/HEAD` names
/// `default_branch`, as a clone of a repository with that default branch
/// has it. There is no origin behind it.
pub fn checkout_with_default_branch(default_branch: &str) -> TempGitRepo {
    let checkout = TempGitRepo::new();
    checkout.write_file("README.md", "scratch\n");
    checkout.commit("first");
    let default_ref = format!("refs/remotes/origin/{default_branch}");
    checkout.run_git(&["update-ref", &default_ref, "HEAD"]);
    checkout.run_git(&["symbolic-ref", "refs/remotes/origin/HEAD", &default_ref]);
    checkout
}

/// Record `checkout` as the worktree of `branch`.
pub fn use_as_worktree(store: &Store, branch: &Branch, checkout: &TempGitRepo) {
    store
        .create_workdir(
            &Workdir::new(&branch.project_id, checkout.path().to_str().unwrap())
                .with_branch(&branch.id),
        )
        .unwrap();
}

/// Give `branch` a worktree whose repository's default branch is
/// `default_branch`. Keep the checkout for as long as the store is read.
pub fn worktree_with_default_branch(
    store: &Store,
    branch: &Branch,
    default_branch: &str,
) -> TempGitRepo {
    let checkout = checkout_with_default_branch(default_branch);
    use_as_worktree(store, branch, &checkout);
    checkout
}
