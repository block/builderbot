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
//! - **Parent first, child behind.** As the last, but `q` was forked from
//!   `p`'s first commit and `p` gained its second afterwards. `p`'s merged
//!   head is then not in `q`'s history, so "is `p`'s head under `q`'s?"
//!   does not tell this order from the first.
//!
//! So the heads the rows name are only where git looks. A head is the old
//! tip of a restack, refuses a squash and sets the card's flag only when
//! `main` already has the change of the commits up to it: merging the head
//! into `main` changes nothing (`git::restack`, `git::stack_flags`). `q`'s
//! head passes in the first order and fails in the other two, where `p`'s
//! own head is what is left to find.
//!
//! In each test below, take that check out and the parent-first half
//! fails: `c` loses `q 1`.

use super::*;
use crate::git::{BranchGitStateQuery, EnvSource, FetchMode, StackGitState, WorktreeStatusScope};
use crate::test_utils::stack_project::StackProject;

/// How `q`'s pull request was merged into `p`.
#[derive(Clone, Copy, Debug)]
enum QMerge {
    MergeCommit,
    Squash,
}

const Q_MERGES: [QMerge; 2] = [QMerge::MergeCommit, QMerge::Squash];

/// Which pull request was merged first, and where `q` was forked from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    /// `q` into `p`, then `p` into `main`.
    ChildFirst,
    /// `p` into `main`, then `q` into the leftover `p`.
    ParentFirst,
    /// [`Order::ParentFirst`], with `q` forked from `p`'s first commit.
    ParentFirstChildBehind,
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

fn merge_q_into_p(stack: &Stack, q_merge: QMerge) {
    stack.author(&["checkout", "p"]);
    match q_merge {
        QMerge::MergeCommit => {
            stack.author(&[
                "merge",
                "--no-ff",
                "q",
                "-m",
                "Merge pull request #2 from q",
            ]);
        }
        QMerge::Squash => {
            stack.author(&["merge", "--squash", "q"]);
            stack.author(&["commit", "-m", "q (#2)"]);
        }
    }
    stack.author(&["push", "origin", "p"]);
    stack.author(&["push", "origin", "--delete", "q"]);
}

fn squash_p_into_main(stack: &Stack) {
    stack.author(&["checkout", "main"]);
    stack.author(&["merge", "--squash", "p"]);
    stack.author(&["commit", "-m", "p (#1)"]);
    stack.author(&["push", "origin", "main"]);
}

fn merged(order: Order, q_merge: QMerge) -> Merged {
    let stack = Stack::new();
    let author = stack.author.path();
    let behind = order == Order::ParentFirstChildBehind;

    // `p` on `main`, `q` on `p`. `p`'s two commits are to one file, so a
    // replay of the first onto their squash conflicts. Where `q` is behind
    // `p`, the second is to a file of its own and comes after `q` forked.
    stack.author(&["checkout", "--no-track", "-b", "p", "origin/main"]);
    commit(author, "p.txt", "p 1");
    if !behind {
        commit(author, "p.txt", "p 2");
    }
    stack.author(&["push", "origin", "p"]);
    stack.author(&["checkout", "-b", "q"]);
    let q_head = commit(author, "q.txt", "q 1");
    stack.author(&["push", "origin", "q"]);
    if behind {
        stack.author(&["checkout", "p"]);
        commit(author, "p-2.txt", "p 2");
        stack.author(&["push", "origin", "p"]);
    }

    // `c` on `q`, in the clone that only fetches.
    stack.fetch();
    stack.clone(&["checkout", "--no-track", "-b", "c", "origin/q"]);
    commit(stack.clone.path(), "c.txt", "c 1");

    let p_head = match order {
        Order::ChildFirst => {
            merge_q_into_p(&stack, q_merge);
            let p_head = stack.author(&["rev-parse", "p"]);
            squash_p_into_main(&stack);
            stack.author(&["push", "origin", "--delete", "p"]);
            p_head
        }
        Order::ParentFirst | Order::ParentFirstChildBehind => {
            let p_head = stack.author(&["rev-parse", "p"]);
            squash_p_into_main(&stack);
            // `p`'s branch is kept, and `q`'s pull request goes into it.
            merge_q_into_p(&stack, q_merge);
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

    fn staged(&self) -> String {
        self.stack.clone(&["diff", "--cached", "--name-only"])
    }

    fn flags(&self) -> StackGitState {
        let inputs = self.inputs();
        let query = BranchGitStateQuery {
            branch_name: "c",
            remote_branch: "c",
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

    /// The line a restack prints for a head it did not take for the old
    /// tip.
    fn kept_note(&self, head: &str) -> String {
        format!(
            "Restack: {} is the head of a merged pull request and is on this branch, but origin/main does not have all of the changes up to it. Its commits are kept and replayed with the rest of this branch.\n",
            self.short(head)
        )
    }
}

/// The store names the same two heads for `c` in every order: the rows
/// cannot tell the orders apart, so what is done with a head cannot rest
/// on them.
#[test]
fn the_rows_name_the_same_heads_whichever_was_merged_first() {
    for order in [
        Order::ChildFirst,
        Order::ParentFirst,
        Order::ParentFirstChildBehind,
    ] {
        let merged = merged(order, QMerge::MergeCommit);
        let named: Vec<(u64, String)> = merged
            .inputs()
            .merged_parents
            .into_iter()
            .map(|head| (head.pr_number, head.branch_name))
            .collect();

        assert_eq!(
            named,
            [(2, "q".to_string()), (1, "p".to_string())],
            "{order:?}"
        );
        assert!(!merged.inputs().stacked, "{order:?}");
    }
}

/// Rebase on `c` leaves behind what `main` has and nothing else. With `q`
/// merged first that is `p`'s two commits and `q`'s. With `p` merged first
/// it is `p`'s two: `q`'s commit stays on `c`, and the restack says why.
/// Either way `c`'s files are what they were.
#[test]
fn a_restack_leaves_behind_only_the_commits_main_has_in_either_merge_order() {
    for q_merge in Q_MERGES {
        let child_first = merged(Order::ChildFirst, q_merge);
        let c_tree = child_first.c_tree();
        let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &child_first.inputs());
        let run = run_steps(&child_first.stack, &steps);
        assert_eq!(run.ended, Ended::Completed, "{q_merge:?} {:?}", run.outputs);
        assert!(
            run.outputs[1].contains(&format!(
                "Restack: 3 commit(s) up to {}",
                child_first.short(&child_first.q_head)
            )),
            "{q_merge:?} {}",
            run.outputs[1]
        );
        assert!(
            !run.outputs[1].contains("are kept and replayed"),
            "{q_merge:?} {}",
            run.outputs[1]
        );
        assert_eq!(child_first.subjects(), ["c 1"], "{q_merge:?}");
        assert_eq!(child_first.c_tree(), c_tree, "{q_merge:?}");

        let parent_first = merged(Order::ParentFirst, q_merge);
        assert_eq!(parent_first.subjects(), ["p 1", "p 2", "q 1", "c 1"]);
        let c_tree = parent_first.c_tree();
        let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &parent_first.inputs());
        let run = run_steps(&parent_first.stack, &steps);
        assert_eq!(run.ended, Ended::Completed, "{q_merge:?} {:?}", run.outputs);
        assert!(
            run.outputs[1].contains(&format!(
                "Restack: 2 commit(s) up to {}",
                parent_first.short(&parent_first.p_head)
            )),
            "{q_merge:?} {}",
            run.outputs[1]
        );
        assert!(
            run.outputs[1].contains(&parent_first.kept_note(&parent_first.q_head)),
            "{q_merge:?} {}",
            run.outputs[1]
        );
        assert_eq!(parent_first.subjects(), ["q 1", "c 1"], "{q_merge:?}");
        assert_eq!(
            parent_first.stack.clone(&["rev-parse", "c~2"]),
            parent_first.stack.clone(&["rev-parse", "origin/main"]),
            "{q_merge:?}"
        );
        assert_eq!(parent_first.c_tree(), c_tree, "{q_merge:?}");
        assert!(parent_first.stack.clone.path().join("q.txt").exists());
    }
}

/// Squash on `c` is refused in both orders, for the commits the restack
/// would leave behind: three with `q` merged first, `p`'s two with `p`
/// merged first. After that restack the squash goes through, and `q`'s
/// file is staged with `c`'s where `main` does not have it.
#[test]
fn a_squash_is_refused_for_the_commits_main_has_in_either_merge_order() {
    for q_merge in Q_MERGES {
        for (order, refusal_count, refusal_tip, staged_after) in [
            (Order::ChildFirst, 3, "q", "c.txt"),
            (Order::ParentFirst, 2, "p", "c.txt\nq.txt"),
        ] {
            let merged = merged(order, q_merge);
            let tip = match refusal_tip {
                "q" => merged.q_head.clone(),
                _ => merged.p_head.clone(),
            };
            let head = merged.stack.clone(&["rev-parse", "HEAD"]);
            let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &merged.inputs());
            assert_eq!(command_at(&steps, 1).0, "Check for a parent's commits");

            let run = run_steps(&merged.stack, &steps);

            assert_eq!(
                run.ended,
                Ended::Aborted(1),
                "{order:?} {q_merge:?} {:?}",
                run.outputs
            );
            assert!(
                run.outputs[1].starts_with(&format!(
                    "Restack first: {refusal_count} commit(s) up to {}",
                    merged.short(&tip)
                )),
                "{order:?} {q_merge:?} {}",
                run.outputs[1]
            );
            assert_eq!(merged.stack.clone(&["rev-parse", "HEAD"]), head);
            assert_eq!(merged.staged(), "");

            // The restack the refusal sends the user to, then the squash.
            let rebase = steps_in_stack(PipelineKind::Rebase, "main", "main", &merged.inputs());
            assert_eq!(run_steps(&merged.stack, &rebase).ended, Ended::Completed);
            let run = run_steps(&merged.stack, &steps);
            assert!(
                matches!(run.ended, Ended::ReachedAgent(_)),
                "{order:?} {q_merge:?} {:?}",
                run.outputs
            );
            assert_eq!(merged.staged(), staged_after, "{order:?} {q_merge:?}");
        }
    }
}

/// `c`'s card counts the commits the restack would leave behind and names
/// the pull request they were merged as: three as #2 with `q` merged
/// first, two as #1 with `p` merged first.
#[test]
fn a_card_flags_the_commits_main_has_in_either_merge_order() {
    for q_merge in Q_MERGES {
        let child_first = merged(Order::ChildFirst, q_merge);
        let flags = child_first.flags();
        assert!(flags.contains_merged_parent, "{q_merge:?}");
        let commits = flags.parent_commits.expect("the parents' commits");
        assert_eq!(commits.count, 3, "{q_merge:?}");
        assert_eq!(commits.tip_sha, child_first.q_head, "{q_merge:?}");
        assert_eq!(commits.merged_pr_number, Some(2), "{q_merge:?}");
        assert_eq!(commits.merged_branch_name.as_deref(), Some("q"));

        let parent_first = merged(Order::ParentFirst, q_merge);
        let flags = parent_first.flags();
        assert!(flags.contains_merged_parent, "{q_merge:?}");
        assert!(!flags.parent_rewritten, "{q_merge:?}");
        let commits = flags.parent_commits.expect("p's commits");
        assert_eq!(commits.count, 2, "{q_merge:?}");
        assert_eq!(commits.tip_sha, parent_first.p_head, "{q_merge:?}");
        assert_eq!(commits.merged_pr_number, Some(1), "{q_merge:?}");
        assert_eq!(commits.merged_branch_name.as_deref(), Some("p"));
    }
}

/// `p` merged first, with `q` forked from `p`'s first commit. `p`'s merged
/// head is not on `c` and `main` lacks what `q`'s head brings, so there is
/// nothing a restack may leave behind: the rebase is the plain one, with
/// the reason on screen. Git drops `p`'s first commit when it comes out
/// empty on the squash that has it, and `c` keeps `q`'s commit and its
/// own.
#[test]
fn a_restack_keeps_a_child_that_was_behind_its_parent_and_merged_after_it() {
    for q_merge in Q_MERGES {
        let merged = merged(Order::ParentFirstChildBehind, q_merge);
        assert_eq!(merged.subjects(), ["p 1", "q 1", "c 1"]);
        // What "is `p`'s head under `q`'s?" would go by.
        assert!(!merged.stack.branch_has("c", &merged.p_head));
        let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &merged.inputs());

        let run = run_steps(&merged.stack, &steps);

        assert_eq!(run.ended, Ended::Completed, "{q_merge:?} {:?}", run.outputs);
        assert!(
            !run.outputs[1].contains("stay behind"),
            "{q_merge:?} {}",
            run.outputs[1]
        );
        assert!(
            run.outputs[1].contains(&merged.kept_note(&merged.q_head)),
            "{q_merge:?} {}",
            run.outputs[1]
        );
        assert_eq!(merged.subjects(), ["q 1", "c 1"], "{q_merge:?}");
        for file in ["p.txt", "p-2.txt", "q.txt", "c.txt"] {
            assert!(merged.stack.clone.path().join(file).exists(), "{file}");
        }
        // No head was kept for a restack that left nothing behind.
        assert_eq!(
            merged
                .stack
                .clone(&["for-each-ref", "refs/staged/pre-restack"]),
            "",
            "{q_merge:?}"
        );
    }
}

/// The squash of that branch is not refused, since no restack would leave
/// anything behind. `p`'s first commit is folded in with `q`'s and `c`'s:
/// kept too much, which shows as a file `main` already has, and not as a
/// lost one.
#[test]
fn a_squash_is_not_refused_for_a_child_that_was_behind_its_parent() {
    for q_merge in Q_MERGES {
        let merged = merged(Order::ParentFirstChildBehind, q_merge);
        let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &merged.inputs());

        let run = run_steps(&merged.stack, &steps);

        assert!(
            matches!(run.ended, Ended::ReachedAgent(_)),
            "{q_merge:?} {:?} {:?}",
            run.ended,
            run.outputs
        );
        assert_eq!(
            run.outputs[1], "No commits of a parent on this branch.\n",
            "{q_merge:?}"
        );
        assert_eq!(merged.staged(), "c.txt\np.txt\nq.txt", "{q_merge:?}");
    }
}

/// And its card has no flag: it says what the restack would do.
#[test]
fn a_card_does_not_flag_a_child_that_was_behind_its_parent() {
    for q_merge in Q_MERGES {
        let merged = merged(Order::ParentFirstChildBehind, q_merge);

        assert_eq!(merged.flags(), StackGitState::default(), "{q_merge:?}");
    }
}
