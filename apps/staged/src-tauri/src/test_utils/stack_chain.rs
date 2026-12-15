//! A project whose branches are stacked and checked out: an in-memory
//! store ([`StackProject`]) and, for each branch, a clone of one bare
//! origin that stands in for its worktree.
//!
//! Shared by the tests of the queue's cross-branch dependencies
//! (`pipeline_dependency`) and of "Restack children"
//! (`prs::restack_children`). Every push here goes to the bare origin in a
//! temp dir.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;

use super::stack_project::StackProject;
use super::stack_repos::{clone_of, commit};
use super::{run_git_in, TempDir, TempGitRepo};
use crate::store::{Branch, Workdir};

pub struct StackChain {
    pub project: StackProject,
    pub origin: TempDir,
    /// Each branch's clone, by branch name.
    clones: RefCell<HashMap<String, TempDir>>,
}

impl Default for StackChain {
    fn default() -> Self {
        Self::new()
    }
}

impl StackChain {
    /// A bare origin whose `main` has one commit, and a project with no
    /// branches yet.
    pub fn new() -> Self {
        let seed = TempGitRepo::new();
        seed.write_file("base.txt", "base\n");
        seed.commit("base");
        let origin = TempDir::new("chain-origin");
        run_git_in(
            seed.path(),
            &["clone", "--bare", ".", origin.path().to_str().unwrap()],
        );
        Self {
            project: StackProject::new(),
            origin,
            clones: RefCell::new(HashMap::new()),
        }
    }

    /// Add `name` on top of `base`, a branch origin has: a clone of its
    /// own with the branch checked out from `origin/<base>`, one commit
    /// (`<name> 1`, in `<name>.txt`) and the branch pushed. In the store it
    /// is a branch of `acme/widgets` based on `base`, with the clone as its
    /// worktree.
    pub fn branch(&self, name: &str, base: &str) -> Branch {
        self.branch_with(name, base, |_| {})
    }

    /// [`Self::branch`], with the store row finished by `prepare` first.
    pub fn branch_with(&self, name: &str, base: &str, prepare: impl FnOnce(&mut Branch)) -> Branch {
        let clone = clone_of(self.origin.path(), &format!("chain-{name}"));
        run_git_in(
            clone.path(),
            &[
                "checkout",
                "--no-track",
                "-b",
                name,
                &format!("origin/{base}"),
            ],
        );
        commit(clone.path(), &format!("{name}.txt"), &format!("{name} 1"));
        run_git_in(clone.path(), &["push", "origin", name]);

        let branch = self
            .project
            .branch_on(&self.project.repo, name, base, prepare);
        let workdir = Workdir::new(&self.project.project.id, &clone.path().to_string_lossy())
            .with_branch(&branch.id);
        self.project.store.create_workdir(&workdir).unwrap();
        self.clones.borrow_mut().insert(name.to_string(), clone);
        branch
    }

    /// The clone `name` is checked out in.
    pub fn path(&self, name: &str) -> PathBuf {
        self.clones.borrow()[name].path().to_path_buf()
    }

    /// Run git in `name`'s clone.
    pub fn git(&self, name: &str, args: &[&str]) -> String {
        run_git_in(&self.path(name), args)
    }

    /// Run git in the bare origin.
    pub fn origin_git(&self, args: &[&str]) -> String {
        run_git_in(self.origin.path(), args)
    }

    /// `name` gains a commit in its clone that is not pushed.
    pub fn commit_unpushed(&self, name: &str) -> String {
        commit(
            &self.path(name),
            &format!("{name}-unpushed.txt"),
            &format!("{name} unpushed"),
        )
    }

    /// `name`'s commit is amended in its clone and force-pushed, as a
    /// "Rebase and force push" of it leaves origin.
    pub fn amend_and_force_push(&self, name: &str) -> String {
        std::fs::write(self.path(name).join(format!("{name}.txt")), "amended\n").unwrap();
        self.git(
            name,
            &[
                "commit",
                "-a",
                "--amend",
                "-m",
                &format!("{name} 1, amended"),
            ],
        );
        self.git(name, &["push", "--force", "origin", name]);
        self.git(name, &["rev-parse", "HEAD"])
    }

    /// The subjects of the commits `branch` has on origin that `base` on
    /// origin lacks, newest first.
    pub fn origin_subjects(&self, base: &str, branch: &str) -> Vec<String> {
        self.origin_git(&["log", "--format=%s", &format!("{base}..{branch}")])
            .lines()
            .map(str::to_string)
            .collect()
    }
}
