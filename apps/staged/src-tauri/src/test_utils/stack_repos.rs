//! Scratch repositories for a stacked branch: a bare origin, a clone the
//! parent branch is written and pushed from, and the clone the stacked
//! branch is checked out in, which only ever fetches.
//!
//! Shared by the tests of the stack flags (`git::stack_flags`), of the
//! restack and the squash guard (`git::restack`) and of the pipelines that
//! run them (`prs`).

use std::fs;
use std::path::Path;
use std::process::Command;

use super::{run_git_in, TempDir, TempGitRepo};
use crate::git::{strip_git_env, MergedParentHead};

/// `main` with one commit on origin; `parent` one commit above it, pushed
/// by `author`; `child` one commit above `parent` in `clone`, where
/// `origin/parent` and `origin/main` are fetched.
pub struct Stack {
    pub origin: TempDir,
    pub author: TempDir,
    pub clone: TempDir,
    /// The parent's first tip, which `child` forked from.
    pub parent_tip: String,
}

/// A clone of `origin` with a committer identity, in a temp dir.
pub fn clone_of(origin: &Path, label: &str) -> TempDir {
    let dir = TempDir::new(label);
    run_git_in(
        origin,
        &[
            "clone",
            origin.to_str().unwrap(),
            dir.path().to_str().unwrap(),
        ],
    );
    run_git_in(dir.path(), &["config", "user.email", "test@example.com"]);
    run_git_in(dir.path(), &["config", "user.name", "Test"]);
    dir
}

/// Write `file` and commit it in `repo`. Returns the commit.
pub fn commit(repo: &Path, file: &str, message: &str) -> String {
    fs::write(repo.join(file), format!("{message}\n")).unwrap();
    run_git_in(repo, &["add", "."]);
    run_git_in(repo, &["commit", "-m", message]);
    run_git_in(repo, &["rev-parse", "HEAD"])
}

/// Append `line` to `file` in `repo` and commit it. Returns the commit.
pub fn append(repo: &Path, file: &str, line: &str, message: &str) -> String {
    let path = repo.join(file);
    let mut content = fs::read_to_string(&path).unwrap();
    content.push_str(line);
    content.push('\n');
    fs::write(path, content).unwrap();
    run_git_in(repo, &["commit", "-a", "-m", message]);
    run_git_in(repo, &["rev-parse", "HEAD"])
}

impl Stack {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let seed = TempGitRepo::new();
        seed.write_file("base.txt", "base\n");
        seed.commit("base");
        let origin = TempDir::new("stack-origin");
        let origin_str = origin.path().to_str().unwrap();
        run_git_in(seed.path(), &["clone", "--bare", ".", origin_str]);

        let author = clone_of(origin.path(), "stack-author");
        run_git_in(author.path(), &["checkout", "-b", "parent"]);
        let parent_tip = commit(author.path(), "parent.txt", "parent 1");
        run_git_in(author.path(), &["push", "origin", "parent"]);

        let clone = clone_of(origin.path(), "stack-clone");
        run_git_in(
            clone.path(),
            &["checkout", "--no-track", "-b", "child", "origin/parent"],
        );
        commit(clone.path(), "child.txt", "child 1");

        Self {
            origin,
            author,
            clone,
            parent_tip,
        }
    }

    /// [`Self::new`] with a second commit on the parent, under the child,
    /// that changes the file the first one added. `parent_tip` is that
    /// second commit.
    ///
    /// A squash of one commit is the same patch as the commit, and a rebase
    /// drops a commit whose patch its target already has. So a child of a
    /// one-commit parent that was squash-merged rebases cleanly either way.
    /// With two commits the squash matches neither, and replaying the first
    /// one conflicts with it.
    pub fn with_two_parent_commits() -> Self {
        let mut stack = Self::new();
        stack.parent_tip = commit(stack.author.path(), "parent.txt", "parent 2");
        stack.author(&["push", "origin", "parent"]);
        stack.fetch();
        stack.clone(&["rebase", "origin/parent"]);
        stack
    }

    /// [`Self::new`] with a second commit on the parent, under the child,
    /// that appends a line to `base.txt`, the file `main` has had from its
    /// first commit: an entry in a changelog, a lockfile or a list of
    /// migrations. `parent_tip` is that second commit.
    pub fn with_a_parent_that_appends_to_a_list() -> Self {
        let mut stack = Self::new();
        stack.parent_tip = append(stack.author.path(), "base.txt", "from parent", "parent 2");
        stack.author(&["push", "origin", "parent"]);
        stack.fetch();
        stack.clone(&["rebase", "origin/parent"]);
        stack
    }

    /// After [`Self::with_a_parent_that_appends_to_a_list`]: the parent is
    /// squash-merged into `main`, and another change then appends its own
    /// line to the list, right after the parent's. `main` has all of the
    /// parent's change, and merging the parent's head into it conflicts
    /// all the same, since both added lines at the one place.
    pub fn another_change_appends_after_the_parents_line(&self) {
        self.squash_merge_parent_on_origin();
        append(
            self.author.path(),
            "base.txt",
            "from another",
            "another (#103)",
        );
        self.author(&["push", "origin", "main"]);
        self.fetch();
    }

    /// After [`Self::with_two_parent_commits`]: the parent is squash-merged
    /// into `main`, and `main` then changes the parent's own line again.
    /// Merging the parent's head into it conflicts.
    pub fn the_base_edits_the_parents_line_again(&self) {
        self.squash_merge_parent_on_origin();
        commit(self.author.path(), "parent.txt", "parent 3, on main");
        self.author(&["push", "origin", "main"]);
        self.fetch();
    }

    pub fn author(&self, args: &[&str]) -> String {
        run_git_in(self.author.path(), args)
    }

    pub fn clone(&self, args: &[&str]) -> String {
        run_git_in(self.clone.path(), args)
    }

    /// Bring the clone's remote-tracking refs up to origin, as a state
    /// build's fetch does.
    pub fn fetch(&self) {
        self.clone(&["fetch", "--prune", "origin"]);
    }

    /// The parent gains a commit on origin.
    pub fn parent_gains_a_commit(&self) -> String {
        let tip = commit(self.author.path(), "parent-2.txt", "parent 2");
        self.author(&["push", "origin", "parent"]);
        self.fetch();
        tip
    }

    /// The parent's commit is amended and force-pushed.
    pub fn parent_is_amended(&self) -> String {
        let tip = self.amend_parent_on_origin();
        self.fetch();
        tip
    }

    /// [`Self::parent_is_amended`] before the clone has fetched it.
    pub fn amend_parent_on_origin(&self) -> String {
        fs::write(self.author.path().join("parent.txt"), "amended\n").unwrap();
        self.author(&["commit", "-a", "--amend", "-m", "parent 1, amended"]);
        self.author(&["push", "--force", "origin", "parent"]);
        self.author(&["rev-parse", "HEAD"])
    }

    /// The parent is squash-merged into `main` and its branch deleted, as
    /// GitHub does it, after which the child is retargeted onto `main`.
    pub fn parent_is_squash_merged(&self) {
        self.squash_merge_parent_on_origin();
        self.fetch();
    }

    /// [`Self::parent_is_squash_merged`] before the clone has fetched it.
    pub fn squash_merge_parent_on_origin(&self) {
        self.author(&["checkout", "main"]);
        self.author(&["merge", "--squash", "parent"]);
        self.author(&["commit", "-m", "parent (#101)"]);
        self.author(&["push", "origin", "main"]);
        self.author(&["push", "origin", "--delete", "parent"]);
    }

    /// The subjects of the commits the child has that `base` lacks, newest
    /// first.
    pub fn child_subjects(&self, base: &str) -> Vec<String> {
        self.clone(&["log", "--format=%s", &format!("{base}..child")])
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Whether `commit` is in the child's history.
    pub fn child_has(&self, commit: &str) -> bool {
        self.clone(&["rev-list", "child"])
            .lines()
            .any(|sha| sha == commit)
    }

    /// Whether `commit` is in the history of `branch` in the clone.
    pub fn branch_has(&self, branch: &str, commit: &str) -> bool {
        self.clone(&["rev-list", branch])
            .lines()
            .any(|sha| sha == commit)
    }

    pub fn merged_parent(&self) -> MergedParentHead {
        MergedParentHead {
            pr_number: 101,
            branch_name: "parent".to_string(),
            head_sha: self.parent_tip.clone(),
        }
    }

    /// What `git merge-base --fork-point origin/parent HEAD` answers in the
    /// clone, `None` when git finds none.
    pub fn git_fork_point(&self) -> Option<String> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(self.clone.path())
            .args(["merge-base", "--fork-point", "origin/parent", "HEAD"])
            .output()
            .unwrap();
        let fork_point = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (output.status.success() && !fork_point.is_empty()).then_some(fork_point)
    }
}

/// What a shell command produced: the two things a pipeline sees of a
/// step, its exit status and its combined output.
pub struct StepRun {
    pub success: bool,
    pub output: String,
}

/// Run `command` in `dir` the way a pipeline step runs (`<shell> -c`),
/// isolated from the developer's own git config.
pub fn run_step(shell: &str, dir: &Path, command: &str) -> StepRun {
    let mut process = Command::new(shell);
    process.arg("-c").arg(command).current_dir(dir);
    strip_git_env(&mut process);
    process
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let output = process.output().expect("shell should spawn");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    StepRun {
        success: output.status.success(),
        output: text,
    }
}

/// The shells a pipeline step must work under: `sh` always, and `dash`
/// (the `/bin/sh` of Debian and Ubuntu, so of Blox workspaces) where the
/// machine has one.
pub fn shells() -> Vec<&'static str> {
    let mut shells = vec!["sh"];
    if Path::new("/bin/dash").exists() {
        shells.push("/bin/dash");
    }
    shells
}
