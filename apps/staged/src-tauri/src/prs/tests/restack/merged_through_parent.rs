//! A pull request that reached a branch's base by way of its own parent's
//! merged pull request is a parent's work on the branches above it.
//!
//! The stack is `main` <- `p` <- `q` <- `c`, and the project has all
//! three. `q` is merged into `p`, with a merge commit or a squash, and its
//! branch is deleted. `p` is then squash-merged into `main` and deleted.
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
use crate::git::{BranchGitStateQuery, EnvSource, FetchMode, StackGitState, WorktreeStatusScope};
use crate::test_utils::stack_project::StackProject;

/// How `q`'s pull request was merged into `p`.
#[derive(Clone, Copy, Debug)]
enum QMerge {
    MergeCommit,
    Squash,
}

const Q_MERGES: [QMerge; 2] = [QMerge::MergeCommit, QMerge::Squash];

struct MergedThrough {
    /// `c` is checked out in `stack.clone`, one commit above `q`.
    stack: Stack,
    project: StackProject,
    c: store::Branch,
    /// The head of `p`'s merged pull request: the commit `q`'s merge made.
    p_head: String,
    /// The head of `q`'s merged pull request, which `c` forked from.
    q_head: String,
}

fn merged_through(q_merge: QMerge) -> MergedThrough {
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
        p_head,
        q_head,
    }
}

impl MergedThrough {
    fn p(&self) -> MergedParentHead {
        MergedParentHead {
            pr_number: 1,
            branch_name: "p".to_string(),
            head_sha: self.p_head.clone(),
        }
    }

    fn q(&self) -> MergedParentHead {
        MergedParentHead {
            pr_number: 2,
            branch_name: "q".to_string(),
            head_sha: self.q_head.clone(),
        }
    }

    /// What `c`'s pipelines and its git state are told about its place in
    /// the project.
    fn inputs(&self) -> StackFlagsInputs {
        branch_stack_flags_inputs(&self.project.store, &self.c)
    }

    /// What they were told while a merged head counted only when its own
    /// base was `c`'s base: `p`'s, and not `q`'s.
    fn inputs_without_qs_head(&self) -> StackFlagsInputs {
        merged_only(vec![self.p()])
    }

    /// The subjects of `c`'s commits that `main` lacks, oldest first.
    fn subjects(&self) -> Vec<String> {
        self.stack
            .clone(&["log", "--reverse", "--format=%s", "origin/main..c"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn flags(&self, inputs: &StackFlagsInputs) -> StackGitState {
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
}

/// Both merged heads are asked about for `c`, newest first: `q`'s went
/// into `main` by way of `p`. `c` is a root by its base, so it is not
/// "stacked", and git is asked only because of the heads.
#[test]
fn a_head_merged_through_a_merged_parent_is_asked_about() {
    for q_merge in Q_MERGES {
        let merged = merged_through(q_merge);

        let inputs = merged.inputs();

        assert!(!inputs.stacked, "{q_merge:?}");
        assert_eq!(
            inputs.merged_parents,
            [merged.q(), merged.p()],
            "{q_merge:?}"
        );
        assert!(inputs.query().asks_git());
    }
}

/// Rebase on `c` is a restack: `p`'s two commits and `q`'s stay behind and
/// `c` keeps its own, on `main`. Told about `p`'s head alone, the rebase
/// replays `p`'s commits onto their squash and stops on the first.
#[test]
fn a_restack_leaves_the_commits_of_both_merged_parents_behind() {
    for q_merge in Q_MERGES {
        let merged = merged_through(q_merge);
        assert_eq!(merged.subjects(), ["p 1", "p 2", "q 1", "c 1"]);
        let c_tree = merged.stack.clone(&["rev-parse", "c^{tree}"]);
        let steps = steps_in_stack(PipelineKind::Rebase, "main", "main", &merged.inputs());

        let run = run_steps(&merged.stack, &steps);

        assert_eq!(run.ended, Ended::Completed, "{q_merge:?} {:?}", run.outputs);
        assert!(
            run.outputs[1].contains(&format!(
                "Restack: 3 commit(s) up to {}",
                &merged.q_head[..7]
            )),
            "{q_merge:?} {}",
            run.outputs[1]
        );
        for left_behind in ["p 1", "p 2", "q 1"] {
            assert!(
                run.outputs[1].contains(left_behind),
                "{q_merge:?} {left_behind}: {}",
                run.outputs[1]
            );
        }
        assert_eq!(merged.subjects(), ["c 1"], "{q_merge:?}");
        assert_eq!(
            merged.stack.clone(&["rev-parse", "c~1"]),
            merged.stack.clone(&["rev-parse", "origin/main"])
        );
        // `c`'s files are what they were: its own, and the parents' from
        // the squash on `main`.
        assert_eq!(merged.stack.clone(&["rev-parse", "c^{tree}"]), c_tree);

        // What `p`'s head alone did to the same branch.
        let told = merged_through(q_merge);
        let steps = steps_in_stack(
            PipelineKind::Rebase,
            "main",
            "main",
            &told.inputs_without_qs_head(),
        );
        let run = run_steps(&told.stack, &steps);
        assert_eq!(run.ended, Ended::HandedOff(1), "{q_merge:?}");
        assert!(
            !run.outputs[1].contains("Restack:"),
            "{q_merge:?} {}",
            run.outputs[1]
        );
    }
}

/// Squash on `c` is refused at its guard and changes nothing. Told about
/// `p`'s head alone, the guard passes and the soft reset stages `p`'s and
/// `q`'s files with `c`'s for the one commit.
#[test]
fn a_squash_is_refused_for_the_commits_of_both_merged_parents() {
    for q_merge in Q_MERGES {
        let merged = merged_through(q_merge);
        let head = merged.stack.clone(&["rev-parse", "HEAD"]);
        let steps = steps_in_stack(PipelineKind::Squash, "main", "main", &merged.inputs());
        assert_eq!(command_at(&steps, 1).0, "Check for a parent's commits");

        let run = run_steps(&merged.stack, &steps);

        assert_eq!(
            run.ended,
            Ended::Aborted(1),
            "{q_merge:?} {:?}",
            run.outputs
        );
        assert!(
            run.outputs[1].starts_with(&format!(
                "Restack first: 3 commit(s) up to {}",
                &merged.q_head[..7]
            )),
            "{q_merge:?} {}",
            run.outputs[1]
        );
        assert_eq!(merged.stack.clone(&["rev-parse", "HEAD"]), head);
        assert_eq!(merged.stack.clone(&["diff", "--cached", "--name-only"]), "");

        // What `p`'s head alone did to the same branch.
        let told = merged_through(q_merge);
        let steps = steps_in_stack(
            PipelineKind::Squash,
            "main",
            "main",
            &told.inputs_without_qs_head(),
        );
        let run = run_steps(&told.stack, &steps);
        assert!(
            matches!(run.ended, Ended::ReachedAgent(_)),
            "{q_merge:?} {:?}",
            run.ended
        );
        assert_eq!(
            told.stack.clone(&["diff", "--cached", "--name-only"]),
            "c.txt\np.txt\nq.txt",
            "{q_merge:?}"
        );
    }
}

/// `c`'s card says "contains merged #2" and counts the three commits that
/// are its parents'. Told about `p`'s head alone, no flag is set.
#[test]
fn a_card_flags_the_commits_of_both_merged_parents() {
    for q_merge in Q_MERGES {
        let merged = merged_through(q_merge);

        let flags = merged.flags(&merged.inputs());

        assert!(flags.contains_merged_parent, "{q_merge:?}");
        assert!(!flags.parent_rewritten, "{q_merge:?}");
        let commits = flags.parent_commits.expect("the parents' commits");
        assert_eq!(commits.count, 3, "{q_merge:?}");
        assert_eq!(commits.merged_pr_number, Some(2));
        assert_eq!(commits.merged_branch_name.as_deref(), Some("q"));

        assert_eq!(
            merged.flags(&merged.inputs_without_qs_head()),
            StackGitState::default(),
            "{q_merge:?}"
        );
    }
}

/// The rule keeps out what it was written to keep out, in the same
/// project: a pull request merged into a branch whose own pull request is
/// still open has not reached `main`.
#[test]
fn a_head_merged_into_an_open_parent_is_still_not_asked_about() {
    let merged = merged_through(QMerge::MergeCommit);
    let open = merged
        .project
        .branch_with_pr("open-parent", "origin/main", 7, "OPEN");
    merged
        .project
        .branch_on(&merged.project.repo, "into-open", "open-parent", |branch| {
            branch.pr_number = Some(8);
            branch.pr_state = Some("MERGED".to_string());
            branch.pr_head_sha = Some("8".repeat(40));
        });

    assert_eq!(
        merged.inputs().merged_parents,
        [merged.q(), merged.p()],
        "nothing merged into {} is asked about",
        open.branch_name
    );
}
