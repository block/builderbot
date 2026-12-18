//! Scratch checkouts as a local project has them: a bare origin and one
//! clone of it, with a worktree for each branch.
//!
//! The worktrees share the clone's refs, which is what the tests that use
//! this are about: a push from one branch's worktree moves
//! `refs/remotes/origin/<branch>` for every other worktree, with no fetch.
//! ([`StackChain`](super::stack_chain::StackChain) gives each branch a
//! clone of its own, where nothing is shared.)
//!
//! Shared by the tests of "Change base" onto a branch origin lacks
//! (`prs::retarget`) and of the refresh of the branches stacked on a pushed
//! branch (`stack::moved_on_origin`). Every push goes to the bare origin in
//! a temp dir.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;

use super::stack_repos::{clone_of, commit};
use super::{run_git_in, TempDir, TempGitRepo};

pub struct StackWorktrees {
    pub origin: TempDir,
    /// The clone every worktree belongs to, on `main`.
    pub clone: TempDir,
    /// Each branch's worktree, by branch name.
    worktrees: RefCell<HashMap<String, TempDir>>,
}

impl Default for StackWorktrees {
    fn default() -> Self {
        Self::new()
    }
}

impl StackWorktrees {
    /// A bare origin whose `main` has one commit, and a clone of it with
    /// no worktrees yet.
    pub fn new() -> Self {
        let seed = TempGitRepo::new();
        seed.write_file("base.txt", "base\n");
        seed.commit("base");
        let origin = TempDir::new("worktrees-origin");
        run_git_in(
            seed.path(),
            &["clone", "--bare", ".", origin.path().to_str().unwrap()],
        );
        let clone = clone_of(origin.path(), "worktrees-clone");
        Self {
            origin,
            clone,
            worktrees: RefCell::new(HashMap::new()),
        }
    }

    /// Check `name` out in a worktree of its own, started from
    /// `origin/<base>` the way Staged adds one, with one commit (`<name>
    /// 1`, in `<name>.txt`). The branch is not pushed. Returns the
    /// worktree's path.
    pub fn branch(&self, name: &str, base: &str) -> PathBuf {
        let dir = TempDir::new(&format!("worktrees-{name}"));
        run_git_in(
            self.clone.path(),
            &[
                "worktree",
                "add",
                dir.path().to_str().unwrap(),
                "-b",
                name,
                &format!("origin/{base}"),
            ],
        );
        commit(dir.path(), &format!("{name}.txt"), &format!("{name} 1"));
        let path = dir.path().to_path_buf();
        self.worktrees.borrow_mut().insert(name.to_string(), dir);
        path
    }

    /// The worktree `name` is checked out in.
    pub fn path(&self, name: &str) -> PathBuf {
        self.worktrees.borrow()[name].path().to_path_buf()
    }

    /// Run git in `name`'s worktree.
    pub fn git(&self, name: &str, args: &[&str]) -> String {
        run_git_in(&self.path(name), args)
    }

    /// `name` gains a commit in its worktree, in a file of its own.
    pub fn commit(&self, name: &str, message: &str) -> String {
        let file = format!("{}.txt", message.replace(' ', "-"));
        commit(&self.path(name), &file, message)
    }

    /// Push `name` from its worktree as the push pipeline does: to origin
    /// by name, with `extra` (`--force-with-lease`, say) before the remote.
    pub fn push(&self, name: &str, extra: &[&str]) {
        let refspec = format!("{name}:{name}");
        let mut args = vec!["push", "-u"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["origin", &refspec]);
        self.git(name, &args);
    }
}
