//! A squash-merged parent whose lines the base touched again, through the
//! squash pipeline, over rows from the store.
//!
//! The parent's pull request is squash-merged into `main`, and the child
//! ends up based on `main` with the parent's two commits still on it.
//! The parent appended a line to a list, and another change on `main` then
//! appends its own right after it. `main` has all of the parent's change,
//! and merging the parent's head into `main` conflicts, so git shows
//! nothing either way (`git::restack`). Read as "the base lacks the
//! change", that let the squash through: its soft reset goes below the
//! parent's commits and folds their change into the child's one commit,
//! with nothing said.
//!
//! The rebase and the card for the same case are held in
//! `git::restack::tests::change_on_base` and `git::stack_flags::tests`.

use super::*;
use crate::test_utils::stack_project::StackProject;

struct Touched {
    /// `child` is checked out in `stack.clone`, one commit above `parent`.
    stack: Stack,
    project: StackProject,
    child: store::Branch,
}

/// The review's case: another change appends a line right after the one
/// the parent added.
fn touched() -> Touched {
    let stack = Stack::with_a_parent_that_appends_to_a_list();
    stack.another_change_appends_after_the_parents_line();
    let project = StackProject::new();
    project.branch_on(&project.repo, "parent", "origin/main", |branch| {
        branch.pr_number = Some(101);
        branch.pr_state = Some("MERGED".to_string());
        branch.pr_head_sha = Some(stack.parent_tip.clone());
    });
    let child = project.branch("child", "origin/main");
    Touched {
        stack,
        project,
        child,
    }
}

impl Touched {
    fn inputs(&self) -> StackFlagsInputs {
        branch_stack_flags_inputs(&self.project.store, &self.child)
    }

    fn short_parent_tip(&self) -> String {
        self.stack
            .clone(&["rev-parse", "--short", &self.stack.parent_tip])
    }

    fn staged(&self) -> Vec<String> {
        self.stack
            .clone(&["diff", "--cached", "--name-only"])
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// The squash is refused at its guard, after the fetch and before the
/// reset, with nothing changed. The refusal is "Rebase first" with the
/// reason, and not "Restack first": a restack leaves none of these commits
/// behind.
///
/// The unguarded steps show what the refusal is for: the reset goes below
/// the parent's commits, and the parent's files are staged with the
/// child's.
#[test]
fn squash_is_refused_when_git_cannot_show_the_base_has_the_parents_change() {
    let touched = touched();
    let stack = &touched.stack;
    let head = stack.clone(&["rev-parse", "HEAD"]);
    let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &touched.inputs());

    let run = run_steps(stack, &steps);

    assert_eq!(run.ended, Ended::Aborted(1), "{:?}", run.outputs);
    assert_eq!(run.outputs.len(), 2);
    assert!(
        run.outputs[1].starts_with(&format!(
            "Rebase first: 2 commit(s) up to {} on this branch are from a merged pull request, and git could not show whether origin/main already has their changes",
            touched.short_parent_tip()
        )),
        "{}",
        run.outputs[1]
    );
    assert!(
        !run.outputs[1].contains(git::RESTACK_FIRST),
        "{}",
        run.outputs[1]
    );
    assert_eq!(stack.clone(&["rev-parse", "HEAD"]), head);
    assert_eq!(stack.clone(&["status", "--porcelain"]), "");

    let unguarded = build_commit_pipeline_steps(&PipelineKind::Squash, "main", "main").unwrap();
    let run = run_steps(stack, &unguarded);
    assert_eq!(run.ended, Ended::ReachedAgent(3), "{:?}", run.outputs);
    let staged = touched.staged();
    assert!(staged.contains(&"child.txt".to_string()));
    assert!(
        staged.contains(&"parent.txt".to_string()),
        "the parent's file is staged with the child's: {staged:?}"
    );
}
