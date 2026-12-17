//! A pull request that reached a branch's base by way of its own parent's
//! merged pull request is a parent's work on the branches above it.
//!
//! The stack is `main` <- `p` <- `q` <- `c`, and the project has all
//! three. `q` is merged into `p`, with a merge commit, and its branch is
//! deleted. `p` is then squash-merged into `main` and deleted.
//! GitHub retargets `c` each time, so it ends up based on `main`, and it
//! was never restacked in between: it still has `p`'s commits and `q`'s.
//!
//! `q`'s stored base stays `origin/p`, the branch its pull request went
//! into. `p`'s head is the commit that merging `q` made on `p`, which is
//! not in `c`'s history. So of the two merged heads only `q`'s can find
//! the parents' commits on `c`, and a rule that asks only about heads
//! whose own base is `c`'s base passes `p`'s alone. `c` then had no
//! "contains merged" chip, its Rebase replayed `p`'s and `q`'s commits
//! onto their own squash, and its Squash was not guarded: the soft reset
//! goes below `p`'s commits and stages them with `c`'s.
//!
//! `q` went into `main` by way of `p`, whose own pull request is merged
//! (`stack::git_flag_inputs`), so its head is asked about for `c`.

use super::*;
use crate::test_utils::stack_project::StackProject;

struct MergedThrough {
    /// `c` is checked out in `stack.clone`, one commit above `q`.
    stack: Stack,
    project: StackProject,
    c: store::Branch,
    /// The head of `q`'s merged pull request, which `c` forked from.
    q_head: String,
}

fn merged_through() -> MergedThrough {
    let stack = Stack::new();
    let author = stack.author.path();

    // `p` on `main` with two commits to one file, so a replay of the first
    // onto their squash conflicts. `q` on `p`.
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

    // `q` is merged into `p` and deleted.
    stack.author(&["checkout", "p"]);
    stack.author(&[
        "merge",
        "--no-ff",
        "q",
        "-m",
        "Merge pull request #2 from q",
    ]);
    let p_head = stack.author(&["rev-parse", "HEAD"]);
    stack.author(&["push", "origin", "p"]);
    stack.author(&["push", "origin", "--delete", "q"]);

    // `p` is squash-merged into `main` and deleted.
    stack.author(&["checkout", "main"]);
    stack.author(&["merge", "--squash", "p"]);
    stack.author(&["commit", "-m", "p (#1)"]);
    stack.author(&["push", "origin", "main"]);
    stack.author(&["push", "origin", "--delete", "p"]);
    stack.fetch();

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
    // Retargeted onto `p` when `q` was merged, and onto `main` when `p` was.
    let c = project.branch("c", "origin/main");
    MergedThrough {
        stack,
        project,
        c,
        q_head,
    }
}

impl MergedThrough {
    /// What `c`'s pipelines are told about its place in the project.
    fn inputs(&self) -> StackFlagsInputs {
        branch_stack_flags_inputs(&self.project.store, &self.c)
    }
}

/// Squash on `c` is refused at its guard and changes nothing. Told about
/// `p`'s head alone, as a rule that asked only about heads whose own base
/// is `c`'s base did, the guard passed and the soft reset staged `p`'s and
/// `q`'s files with `c`'s for the one commit.
#[test]
fn a_squash_is_refused_for_the_commits_of_both_merged_parents() {
    let merged = merged_through();
    let head = merged.stack.clone(&["rev-parse", "HEAD"]);
    let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &merged.inputs());
    assert_eq!(command_at(&steps, 1).0, "Check for a parent's commits");

    let run = run_steps(&merged.stack, &steps);

    assert_eq!(run.ended, Ended::Aborted(1), "{:?}", run.outputs);
    assert!(
        run.outputs[1].starts_with(&format!(
            "Restack first: 3 commit(s) up to {}",
            &merged.q_head[..7]
        )),
        "{}",
        run.outputs[1]
    );
    assert_eq!(merged.stack.clone(&["rev-parse", "HEAD"]), head);
    assert_eq!(merged.stack.clone(&["diff", "--cached", "--name-only"]), "");
}
