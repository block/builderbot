//! A squash-merged parent whose lines the base touched again, through the
//! pipelines and the card, over rows from the store.
//!
//! The parent's pull request is squash-merged into `main`, and the child
//! ends up based on `main` with the parent's two commits still on it.
//! `main` then changes the parent's lines again. Two ways, both from the
//! review of the merge check:
//!
//! - **A line beside the parent's.** The parent appended a line to a list,
//!   and another change appends its own right after it.
//! - **The parent's own line.** `main` edits the line the parent wrote.
//!
//! In both `main` has all of the parent's change, and merging the parent's
//! head into `main` conflicts, so git shows nothing either way
//! (`git::restack`). Read as "the base lacks the change", that let the
//! squash through: its soft reset goes below the parent's commits and
//! folds their change into the child's one commit, with nothing said, and
//! the card looked clean.
//!
//! What must hold, and what the three readers must agree on:
//!
//! - The squash is refused at its guard, with nothing changed, in words
//!   that say to rebase and not to restack.
//! - The rebase leaves nothing behind, as before, and its line for the
//!   head says that nothing was shown, not that `main` lacks the change.
//! - The card reports the head as one that shows nothing, and sets no flag
//!   that would make its controls say "Restack".

use super::*;
use crate::git::{
    BranchGitStateQuery, EnvSource, FetchMode, ParentCommits, StackGitState, WorktreeStatusScope,
};
use crate::test_utils::stack_project::StackProject;

/// How `main` touched the parent's lines after it took the parent's change.
#[derive(Clone, Copy, Debug)]
enum Touch {
    /// Another change appends a line right after the one the parent added.
    LineBesideTheParents,
    /// `main` edits the parent's own line.
    TheParentsOwnLine,
}

const TOUCHES: [Touch; 2] = [Touch::LineBesideTheParents, Touch::TheParentsOwnLine];

struct Touched {
    /// `child` is checked out in `stack.clone`, one commit above `parent`.
    stack: Stack,
    project: StackProject,
    child: store::Branch,
}

fn touched(touch: Touch) -> Touched {
    let stack = match touch {
        Touch::LineBesideTheParents => {
            let stack = Stack::with_a_parent_that_appends_to_a_list();
            stack.another_change_appends_after_the_parents_line();
            stack
        }
        Touch::TheParentsOwnLine => {
            let stack = Stack::with_two_parent_commits();
            stack.the_base_edits_the_parents_line_again();
            stack
        }
    };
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

    /// The card's flags, from the build a local branch's card makes, with
    /// the runner it uses.
    fn flags(&self) -> StackGitState {
        let inputs = self.inputs();
        let query = BranchGitStateQuery {
            branch_name: "child",
            remote_branch: "child",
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

/// The rows name the parent's merged head for the child, and say the child
/// is stacked on nothing: all the store knows.
#[test]
fn the_rows_name_the_squash_merged_parents_head() {
    for touch in TOUCHES {
        let touched = touched(touch);
        let inputs = touched.inputs();

        assert!(!inputs.stacked, "{touch:?}");
        assert_eq!(
            inputs
                .merged_parents
                .iter()
                .map(|head| (head.pr_number, head.head_sha.as_str()))
                .collect::<Vec<_>>(),
            [(101, touched.stack.parent_tip.as_str())],
            "{touch:?}"
        );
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
    for touch in TOUCHES {
        let touched = touched(touch);
        let stack = &touched.stack;
        let head = stack.clone(&["rev-parse", "HEAD"]);
        let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &touched.inputs());

        let run = run_steps(stack, &steps);

        assert_eq!(run.ended, Ended::Aborted(1), "{touch:?} {:?}", run.outputs);
        assert_eq!(run.outputs.len(), 2, "{touch:?}");
        assert!(
            run.outputs[1].starts_with(&format!(
                "Rebase first: 2 commit(s) up to {} on this branch are from a merged pull request, and git could not show whether origin/main already has their changes",
                touched.short_parent_tip()
            )),
            "{touch:?} {}",
            run.outputs[1]
        );
        assert!(
            run.outputs[1].contains("so nothing was squashed. Rebase this branch, then squash."),
            "{touch:?} {}",
            run.outputs[1]
        );
        assert!(
            !run.outputs[1].contains(git::RESTACK_FIRST),
            "{touch:?} {}",
            run.outputs[1]
        );
        assert_eq!(stack.clone(&["rev-parse", "HEAD"]), head, "{touch:?}");
        assert_eq!(stack.clone(&["status", "--porcelain"]), "", "{touch:?}");

        let unguarded = build_commit_pipeline_steps(&PipelineKind::Squash, "main", "main").unwrap();
        let run = run_steps(stack, &unguarded);
        assert_eq!(
            run.ended,
            Ended::ReachedAgent(3),
            "{touch:?} {:?}",
            run.outputs
        );
        let staged = touched.staged();
        assert!(staged.contains(&"child.txt".to_string()), "{touch:?}");
        assert!(
            staged.contains(&"parent.txt".to_string()),
            "{touch:?}: the parent's file is staged with the child's: {staged:?}"
        );
    }
}

/// The rebase is the plain one: nothing stays behind and no head is kept
/// at a ref. It stops on a commit of the parent's, which is handed to an
/// agent with the step's output. That output says git could not show
/// whether `main` has the change, and what a stop on such a commit means.
/// It does not say `main` lacks the change, which `main` has.
#[test]
fn the_rebase_says_nothing_was_shown_and_leaves_nothing_behind() {
    for touch in TOUCHES {
        let touched = touched(touch);
        let stack = &touched.stack;
        let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &touched.inputs());

        let run = run_steps(stack, &steps);

        assert_eq!(
            run.ended,
            Ended::HandedOff(1),
            "{touch:?} {:?}",
            run.outputs
        );
        let output = &run.outputs[1];
        assert!(
            output.contains(&format!(
                "Restack: {} is the head of a merged pull request and is on this branch. Git could not show whether origin/main already has the changes up to it: a merge of the two does not come out clean. Its commits are kept and replayed with the rest of this branch. If the rebase stops on one of them and settling it leaves nothing to commit, origin/main already has that change: skip the commit with git rebase --skip.\n",
                touched.short_parent_tip()
            )),
            "{touch:?} {output}"
        );
        assert!(
            !output.contains("does not have all of the changes"),
            "{touch:?} {output}"
        );
        assert!(!output.contains("stay behind"), "{touch:?} {output}");
        assert_eq!(
            stack.clone(&["for-each-ref", "--format=%(refname)", "refs/staged"]),
            "",
            "{touch:?}"
        );
        assert!(
            stack
                .clone(&["log", "-1", "--format=%s", "REBASE_HEAD"])
                .starts_with("parent "),
            "{touch:?}"
        );
    }
}

/// The card does not look clean: it reports the parent's two commits as
/// ones git shows nothing about. It sets no flag for them, since a restack
/// leaves nothing behind and the card's controls must go on saying
/// "Rebase".
#[test]
fn the_card_reports_the_head_git_shows_nothing_about() {
    for touch in TOUCHES {
        let touched = touched(touch);

        let flags = touched.flags();

        assert_eq!(
            flags,
            StackGitState {
                unshown_merged_parent: Some(ParentCommits {
                    tip_sha: touched.stack.parent_tip.clone(),
                    count: 2,
                    merged_pr_number: Some(101),
                    merged_branch_name: Some("parent".to_string()),
                }),
                ..StackGitState::default()
            },
            "{touch:?}"
        );
        assert!(!flags.carries_parent_commits(), "{touch:?}");
    }
}

/// Where `main` did not touch the parent's lines again, nothing changes:
/// the merge is clean, the parent's commits are carried, the squash is
/// refused with "Restack first" and the card says "contains merged".
#[test]
fn a_base_that_left_the_parents_lines_alone_is_still_a_restack() {
    let stack = Stack::with_a_parent_that_appends_to_a_list();
    stack.parent_is_squash_merged();
    let project = StackProject::new();
    project.branch_on(&project.repo, "parent", "origin/main", |branch| {
        branch.pr_number = Some(101);
        branch.pr_state = Some("MERGED".to_string());
        branch.pr_head_sha = Some(stack.parent_tip.clone());
    });
    let child = project.branch("child", "origin/main");
    let touched = Touched {
        stack,
        project,
        child,
    };

    let flags = touched.flags();
    assert!(flags.contains_merged_parent);
    assert_eq!(flags.unshown_merged_parent, None);

    let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &touched.inputs());
    let run = run_steps(&touched.stack, &steps);
    assert_eq!(run.ended, Ended::Aborted(1), "{:?}", run.outputs);
    assert!(
        run.outputs[1].starts_with("Restack first: 2 commit(s) up to "),
        "{}",
        run.outputs[1]
    );

    let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &touched.inputs());
    let run = run_steps(&touched.stack, &steps);
    assert_eq!(run.ended, Ended::Completed, "{:?}", run.outputs);
    assert!(
        run.outputs[1].contains("Restack: 2 commit(s) up to "),
        "{}",
        run.outputs[1]
    );
    assert_eq!(touched.stack.child_subjects("origin/main"), ["child 1"]);
}
