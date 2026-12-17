//! What a branch carries of a merged parent is read from the repository,
//! and not from the store's rows.
//!
//! The stack is `main` <- `p` <- `q` <- `c`, and the project has all
//! three. Both `p`'s and `q`'s pull requests end up merged, and `c` ends
//! up based on `main` without a restack in between. The rows are then the
//! same whichever was merged first: `p` on `origin/main` and `q` on
//! `origin/p`, both `MERGED`. Only `p`'s recorded head differs, and no
//! reader of the rows looks at it. What `main` has differs a great deal:
//!
//! - **Child first.** `q` is merged into `p`, and `p` is then squash-merged
//!   into `main`. The squash has the changes of both, so everything up to
//!   `q`'s head is on `main` and a restack of `c` leaves it behind. This is
//!   the order of `merged_through_parent`.
//! - **Parent first.** `p` is squash-merged into `main` and its branch is
//!   kept. `q`'s pull request still targets `p` and is then merged into
//!   that leftover. `main` has `p`'s changes and not `q`'s. A restack that
//!   leaves everything up to `q`'s head behind takes `q`'s commit off `c`,
//!   and it is on no base.
//!
//! So the heads the rows name are only where git looks. A head is the old
//! tip of a restack, refuses a squash and sets the card's flag only when
//! `main` already has the change of the commits up to it: merging the head
//! into `main` changes nothing (`git::restack`, `git::stack_flags`). `q`'s
//! head passes in the first order and fails in the other, where `p`'s own
//! head is what is left to find.
//!
//! In the test below, take that check out and the parent-first half fails:
//! `c` loses `q 1`.

use super::*;
use crate::test_utils::stack_project::StackProject;

/// Which pull request was merged first.
#[derive(Clone, Copy, Debug)]
enum Order {
    /// `q` into `p`, then `p` into `main`.
    ChildFirst,
    /// `p` into `main`, then `q` into the leftover `p`.
    ParentFirst,
}

struct Merged {
    /// `c` is checked out in `stack.clone`, one commit above `q`.
    stack: Stack,
    project: StackProject,
    c: store::Branch,
    /// The head of `p`'s pull request when it was merged.
    p_head: String,
    /// The head of `q`'s merged pull request, which `c` forked from.
    q_head: String,
}

/// With a merge commit. How `q` went into `p` changes nothing `main` gets.
fn merge_q_into_p(stack: &Stack) {
    stack.author(&["checkout", "p"]);
    stack.author(&[
        "merge",
        "--no-ff",
        "q",
        "-m",
        "Merge pull request #2 from q",
    ]);
    stack.author(&["push", "origin", "p"]);
    stack.author(&["push", "origin", "--delete", "q"]);
}

fn squash_p_into_main(stack: &Stack) {
    stack.author(&["checkout", "main"]);
    stack.author(&["merge", "--squash", "p"]);
    stack.author(&["commit", "-m", "p (#1)"]);
    stack.author(&["push", "origin", "main"]);
}

fn merged(order: Order) -> Merged {
    let stack = Stack::new();
    let author = stack.author.path();

    // `p` on `main`, `q` on `p`. `p`'s two commits are to one file, so a
    // replay of the first onto their squash conflicts.
    stack.author(&["checkout", "--no-track", "-b", "p", "origin/main"]);
    commit(author, "p.txt", "p 1");
    commit(author, "p.txt", "p 2");
    stack.author(&["push", "origin", "p"]);
    stack.author(&["checkout", "-b", "q"]);
    let q_head = commit(author, "q.txt", "q 1");
    stack.author(&["push", "origin", "q"]);

    // `c` on `q`, in the clone that only fetches.
    stack.fetch();
    stack.clone(&["checkout", "--no-track", "-b", "c", "origin/q"]);
    commit(stack.clone.path(), "c.txt", "c 1");

    let p_head = match order {
        Order::ChildFirst => {
            merge_q_into_p(&stack);
            let p_head = stack.author(&["rev-parse", "p"]);
            squash_p_into_main(&stack);
            stack.author(&["push", "origin", "--delete", "p"]);
            p_head
        }
        Order::ParentFirst => {
            let p_head = stack.author(&["rev-parse", "p"]);
            squash_p_into_main(&stack);
            // `p`'s branch is kept, and `q`'s pull request goes into it.
            merge_q_into_p(&stack);
            p_head
        }
    };
    stack.fetch();

    // The rows, which are the same in every order but for `p`'s head.
    let project = StackProject::new();
    project.branch_on(&project.repo, "p", "origin/main", |branch| {
        branch.pr_number = Some(1);
        branch.pr_state = Some("MERGED".to_string());
        branch.pr_head_sha = Some(p_head.clone());
    });
    project.branch_on(&project.repo, "q", "origin/p", |branch| {
        branch.pr_number = Some(2);
        branch.pr_state = Some("MERGED".to_string());
        branch.pr_head_sha = Some(q_head.clone());
    });
    let c = project.branch("c", "origin/main");
    Merged {
        stack,
        project,
        c,
        p_head,
        q_head,
    }
}

impl Merged {
    /// What `c`'s pipelines and its git state are told about its place in
    /// the project.
    fn inputs(&self) -> StackFlagsInputs {
        branch_stack_flags_inputs(&self.project.store, &self.c)
    }

    /// The subjects of `c`'s commits that `main` lacks, oldest first.
    fn subjects(&self) -> Vec<String> {
        self.stack
            .clone(&["log", "--reverse", "--format=%s", "origin/main..c"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn short(&self, commit: &str) -> String {
        self.stack.clone(&["rev-parse", "--short", commit])
    }

    fn c_tree(&self) -> String {
        self.stack.clone(&["rev-parse", "c^{tree}"])
    }

    /// The line a restack prints for a head it did not take for the old
    /// tip.
    fn kept_note(&self, head: &str) -> String {
        format!(
            "Restack: {} is the head of a merged pull request and is on this branch, but origin/main does not have all of the changes up to it. Its commits are kept and replayed with the rest of this branch.\n",
            self.short(head)
        )
    }
}

/// Rebase on `c` leaves behind what `main` has and nothing else. With `q`
/// merged first that is `p`'s two commits and `q`'s. With `p` merged first
/// it is `p`'s two: `q`'s commit stays on `c`, and the restack says why.
/// Either way `c`'s files are what they were.
#[test]
fn a_restack_leaves_behind_only_the_commits_main_has_in_either_merge_order() {
    let child_first = merged(Order::ChildFirst);
    let c_tree = child_first.c_tree();
    let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &child_first.inputs());
    let run = run_steps(&child_first.stack, &steps);
    assert_eq!(run.ended, Ended::Completed, "{:?}", run.outputs);
    assert!(
        run.outputs[1].contains(&format!(
            "Restack: 3 commit(s) up to {}",
            child_first.short(&child_first.q_head)
        )),
        "{}",
        run.outputs[1]
    );
    assert!(
        !run.outputs[1].contains("are kept and replayed"),
        "{}",
        run.outputs[1]
    );
    assert_eq!(child_first.subjects(), ["c 1"]);
    assert_eq!(child_first.c_tree(), c_tree);

    let parent_first = merged(Order::ParentFirst);
    assert_eq!(parent_first.subjects(), ["p 1", "p 2", "q 1", "c 1"]);
    let c_tree = parent_first.c_tree();
    let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &parent_first.inputs());
    let run = run_steps(&parent_first.stack, &steps);
    assert_eq!(run.ended, Ended::Completed, "{:?}", run.outputs);
    assert!(
        run.outputs[1].contains(&format!(
            "Restack: 2 commit(s) up to {}",
            parent_first.short(&parent_first.p_head)
        )),
        "{}",
        run.outputs[1]
    );
    assert!(
        run.outputs[1].contains(&parent_first.kept_note(&parent_first.q_head)),
        "{}",
        run.outputs[1]
    );
    assert_eq!(parent_first.subjects(), ["q 1", "c 1"]);
    assert_eq!(
        parent_first.stack.clone(&["rev-parse", "c~2"]),
        parent_first.stack.clone(&["rev-parse", "origin/main"])
    );
    assert_eq!(parent_first.c_tree(), c_tree);
    assert!(parent_first.stack.clone.path().join("q.txt").exists());
}
