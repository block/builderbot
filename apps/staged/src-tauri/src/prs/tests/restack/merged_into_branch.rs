//! A pull request that was merged down into a branch, through a branch the
//! project does not have, is that branch's own work and not a parent's.
//!
//! The stack is `main` <- `a` <- `y` <- `x`. `x` is merged into `y` and
//! `y` into `a`, both with merge commits, and `a` pulls. The project has
//! `a` and the merged `x`, whose base is still `origin/y`. It does not have
//! `y`: it was deleted from the project, moved out of it, or was never in
//! it. So nothing links `x` to `a`.
//!
//! `x`'s head is in `a`'s history, and `main` lacks it, which is also what
//! a squash-merged parent's head looks like on a branch that was
//! retargeted onto the parent's base. Told about that head, the rebase of
//! `a` used to leave behind `a`'s own first commit with `y`'s and `x`'s,
//! none of which is on `main`; the squash guard refused `a` and sent the
//! user to that rebase; and `a`'s card said "contains merged #3".
//!
//! Two things now stand between `a` and that. The store does not name the
//! head, as below. And a head that is named is only where git looks: it
//! counts when `main` already has the change of the commits up to it
//! (`merge_order`), and `main` has none of these. So each test also tells
//! the reader about `x`'s head all the same, and nothing is left behind,
//! refused or flagged.
//!
//! What tells the two apart is where the pull request went: `x` was merged
//! into `y`, and `a` is based on `main`. A merged head is a parent's only
//! when its pull request went into this branch's base: its branch's stored
//! base is that base, or leads to it through project branches whose own
//! pull requests are merged (`stack::git_flag_inputs`). The project has no
//! `y`, so nothing says `x` reached `main`. The case that does lead there
//! is in `merged_through_parent`.

use super::*;
use crate::git::{BranchGitStateQuery, EnvSource, FetchMode, StackGitState, WorktreeStatusScope};
use crate::test_utils::stack_project::StackProject;

struct MergedDown {
    /// `a` is checked out in `stack.clone`, with its second commit on top
    /// of the merge of `y`.
    stack: Stack,
    project: StackProject,
    a: store::Branch,
    /// The head of `x`'s merged pull request.
    x_head: String,
}

fn merged_down() -> MergedDown {
    let stack = Stack::new();
    let clone = stack.clone.path();
    stack.clone(&["checkout", "--no-track", "-b", "a", "origin/main"]);
    commit(clone, "a-1.txt", "a 1");
    stack.clone(&["push", "origin", "a"]);

    // `y` on `a`, `x` on `y`, written and merged from the other clone.
    let author = stack.author.path();
    stack.author(&["fetch", "origin"]);
    stack.author(&["checkout", "--no-track", "-b", "y", "origin/a"]);
    commit(author, "y-1.txt", "y 1");
    stack.author(&["checkout", "-b", "x"]);
    let x_head = commit(author, "x-1.txt", "x 1");
    stack.author(&["checkout", "y"]);
    stack.author(&[
        "merge",
        "--no-ff",
        "x",
        "-m",
        "Merge pull request #3 from x",
    ]);
    stack.author(&["checkout", "--no-track", "-b", "a", "origin/a"]);
    stack.author(&[
        "merge",
        "--no-ff",
        "y",
        "-m",
        "Merge pull request #2 from y",
    ]);
    stack.author(&["push", "origin", "a"]);

    // `a` pulls the merge and goes on.
    stack.fetch();
    stack.clone(&["merge", "--ff-only", "origin/a"]);
    commit(clone, "a-2.txt", "a 2");

    let project = StackProject::new();
    let a = project.branch("a", "origin/main");
    project.branch_on(&project.repo, "x", "origin/y", |branch| {
        branch.pr_number = Some(3);
        branch.pr_state = Some("MERGED".to_string());
        branch.pr_head_sha = Some(x_head.clone());
    });
    MergedDown {
        stack,
        project,
        a,
        x_head,
    }
}

impl MergedDown {
    /// What `a`'s pipelines and its git state are told about its place in
    /// the project.
    fn inputs(&self) -> StackFlagsInputs {
        branch_stack_flags_inputs(&self.project.store, &self.a)
    }

    /// What they were told before the rule: every merged head of the
    /// repository that is not stacked on `a` by the project's links.
    fn inputs_with_the_merged_head(&self) -> StackFlagsInputs {
        merged_only(vec![MergedParentHead {
            pr_number: 3,
            branch_name: "x".to_string(),
            head_sha: self.x_head.clone(),
        }])
    }

    /// The subjects of `a`'s commits that `main` lacks, merges left out,
    /// sorted.
    fn subjects(&self) -> Vec<String> {
        let mut subjects: Vec<String> = self
            .stack
            .clone(&["log", "--no-merges", "--format=%s", "origin/main..a"])
            .lines()
            .map(str::to_string)
            .collect();
        subjects.sort();
        subjects
    }

    fn flags(&self, inputs: &StackFlagsInputs) -> StackGitState {
        let query = BranchGitStateQuery {
            branch_name: "a",
            remote_branch: "a",
            base_branch: "main",
            fetch_mode: FetchMode::Never,
            worktree_scope: WorktreeStatusScope::Full,
            stack: inputs.query(),
        };
        git::compute_local_branch_git_state_with(
            self.stack.clone.path(),
            query,
            EnvSource::Lite,
            |_| (),
        )
        .0
        .stack
    }
}

/// The merged `x` is not asked about for `a`: it went into `y`, and `a` is
/// based on `main`. `a` is a root, so it asks git nothing.
#[test]
fn a_pull_request_merged_down_into_a_branch_is_not_asked_about() {
    let merged_down = merged_down();

    assert_eq!(merged_down.inputs(), StackFlagsInputs::default());
    assert!(!merged_down.inputs().query().asks_git());
}

/// Rebase on `a` keeps every commit `a` has: its own two, and the ones it
/// merged in. Told about `x`'s head, the same rebase used to leave three
/// of them behind, on no other branch. It keeps them too, and says why:
/// `main` does not have what they change.
#[test]
fn a_rebase_keeps_the_commits_that_were_merged_down_into_the_branch() {
    let merged_down = merged_down();
    let all = ["a 1", "a 2", "x 1", "y 1"];
    assert_eq!(merged_down.subjects(), all);
    let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &merged_down.inputs());

    let run = run_steps(&merged_down.stack, &steps);

    assert_eq!(run.ended, Ended::Completed, "{:?}", run.outputs);
    assert_eq!(merged_down.subjects(), all);
    assert!(
        !run.outputs[1].contains("stay behind"),
        "{}",
        run.outputs[1]
    );
    for file in ["a-1.txt", "a-2.txt", "x-1.txt", "y-1.txt"] {
        assert!(merged_down.stack.clone.path().join(file).exists(), "{file}");
    }
    // It is the rebase a root branch gets.
    assert_eq!(
        command_at(&steps, 1).1,
        git::rebase_preserving_merge_edits_command("origin/main")
    );

    // Told about the head all the same.
    let told = self::merged_down();
    let steps = steps_in_stack(
        PipelineKind::Rebase,
        "main",
        "main",
        &told.inputs_with_the_merged_head(),
    );
    let run = run_steps(&told.stack, &steps);
    assert_eq!(run.ended, Ended::Completed, "{:?}", run.outputs);
    assert!(
        !run.outputs[1].contains("stay behind"),
        "{}",
        run.outputs[1]
    );
    assert!(
        run.outputs[1].contains(&format!(
            "Restack: {} is the head of a merged pull request and is on this branch, but origin/main does not have all of the changes up to it.",
            &told.x_head[..7]
        )),
        "{}",
        run.outputs[1]
    );
    assert_eq!(told.subjects(), all);
}

/// Squash on `a` is not guarded and goes through: the reset is to `main`,
/// and everything `a` has is staged for its one commit. Told about `x`'s
/// head, the guard used to refuse it with "Restack first". It passes, and
/// the same files are staged.
#[test]
fn a_squash_is_not_refused_for_commits_that_were_merged_down_into_the_branch() {
    let merged_down = merged_down();
    let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &merged_down.inputs());
    let plain = build_commit_pipeline_steps(&PipelineKind::Squash, "main", "main").unwrap();
    assert_eq!(
        serde_json::to_value(&steps).unwrap(),
        serde_json::to_value(&plain).unwrap()
    );

    let run = run_steps(&merged_down.stack, &steps);

    assert_eq!(run.ended, Ended::ReachedAgent(3), "{:?}", run.outputs);
    assert_eq!(
        merged_down.stack.clone(&["rev-parse", "HEAD"]),
        merged_down.stack.clone(&["rev-parse", "origin/main"])
    );
    assert_eq!(
        merged_down
            .stack
            .clone(&["diff", "--cached", "--name-only"]),
        "a-1.txt\na-2.txt\nx-1.txt\ny-1.txt"
    );

    // Told about the head all the same.
    let told = self::merged_down();
    let steps = steps_in_stack(
        PipelineKind::Squash,
        "main",
        "main",
        &told.inputs_with_the_merged_head(),
    );
    assert_eq!(command_at(&steps, 1).0, "Check for a parent's commits");
    let run = run_steps(&told.stack, &steps);
    assert!(
        matches!(run.ended, Ended::ReachedAgent(_)),
        "{:?} {:?}",
        run.ended,
        run.outputs
    );
    assert_eq!(run.outputs[1], "No commits of a parent on this branch.\n");
    assert_eq!(
        told.stack.clone(&["diff", "--cached", "--name-only"]),
        "a-1.txt\na-2.txt\nx-1.txt\ny-1.txt"
    );
}

/// `a`'s card has no "contains merged" flag and counts no parent's commits.
/// Told about `x`'s head, git's flags used to name three of `a`'s commits
/// as `x`'s. They are clear.
#[test]
fn a_card_does_not_flag_commits_that_were_merged_down_into_the_branch() {
    let merged_down = merged_down();

    assert_eq!(
        merged_down.flags(&merged_down.inputs()),
        StackGitState::default()
    );

    assert_eq!(
        merged_down.flags(&merged_down.inputs_with_the_merged_head()),
        StackGitState::default()
    );
}

/// The rule keeps the case it is for. `x` squash-merged into `main` with
/// `a` retargeted onto `main` would have `x` based on `main` too, and its
/// head is then asked about.
#[test]
fn a_pull_request_merged_into_the_branchs_base_is_still_asked_about() {
    let merged_down = merged_down();
    let on_main = merged_down
        .project
        .branch_on(&merged_down.project.repo, "p", "main", |branch| {
            branch.pr_number = Some(9);
            branch.pr_state = Some("MERGED".to_string());
            branch.pr_head_sha = Some("9".repeat(40));
        });

    let inputs = merged_down.inputs();

    assert_eq!(
        inputs.merged_parents,
        [MergedParentHead {
            pr_number: 9,
            branch_name: on_main.branch_name,
            head_sha: "9".repeat(40),
        }]
    );
}
