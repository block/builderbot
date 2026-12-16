//! A merged pull request's head is the old tip of a restack only when the
//! base already has the change of the commits up to it.
//!
//! The heads a restack is told about come from the store's rows, which say
//! where a pull request was meant to go and not what reached the base
//! (`stack::git_flag_inputs`). So a head on the branch, with commits the
//! base lacks, is only a candidate. It is taken when merging it into the
//! base gives the base's own tree ([`CLASSIFY_MERGED_HEAD`]). When the
//! merge changes something, or conflicts, the commits are kept and
//! replayed.
//!
//! A merge that conflicts shows nothing either way. The restack keeps the
//! commits and says that, and not that the base lacks their change. The
//! squash guard does not take it for "the base lacks it" and pass: it
//! refuses, in words of its own.

use super::*;
use crate::test_utils::stack_repos::StepRun;

const PASSED: &str = "No commits of a parent on this branch.\n";

/// A head the rows name that `main` never got: a commit made on the child
/// above the parent's, as a pull request merged into the parent's leftover
/// branch after the parent was squash-merged is. The child goes on above
/// it.
fn late_head(stack: &Stack) -> MergedParentHead {
    let head_sha = commit(stack.clone.path(), "late.txt", "late 1");
    commit(stack.clone.path(), "child-2.txt", "child 2");
    MergedParentHead {
        pr_number: 102,
        branch_name: "late".to_string(),
        head_sha,
    }
}

fn kept_note(stack: &Stack, head: &str, onto: &str) -> String {
    format!(
        "Restack: {} is the head of a merged pull request and is on this branch, but {onto} does not have all of the changes up to it. Its commits are kept and replayed with the rest of this branch.\n",
        stack.clone(&["rev-parse", "--short", head])
    )
}

/// The restack's line for a head that showed nothing.
fn unshown_note(stack: &Stack, head: &str, onto: &str) -> String {
    format!(
        "Restack: {} is the head of a merged pull request and is on this branch. Git could not show whether {onto} already has the changes up to it: a merge of the two does not come out clean. Its commits are kept and replayed with the rest of this branch. If the rebase stops on one of them and settling it leaves nothing to commit, {onto} already has that change: skip the commit with git rebase --skip.\n",
        stack.clone(&["rev-parse", "--short", head])
    )
}

/// The squash guard's refusal for a head that showed nothing.
fn rebase_first(stack: &Stack, count: u32, head: &str, onto: &str) -> String {
    format!(
        "Rebase first: {count} commit(s) up to {} on this branch are from a merged pull request, and git could not show whether {onto} already has their changes: a merge of the two does not come out clean. A squash would fold them into the one commit it makes, so nothing was squashed. Rebase this branch, then squash. The rebase keeps those commits and replays them onto {onto}, and stops on each one that conflicts with it. Where it stops, a commit whose change {onto} already has can be skipped (git rebase --skip), and one it lacks stays on this branch.\n",
        stack.clone(&["rev-parse", "--short", head])
    )
}

/// The guard run in the child's checkout, which it must leave as it was.
fn run_guard(shell: &str, stack: &Stack, inputs: &StackFlagsInputs) -> StepRun {
    let head = stack.clone(&["rev-parse", "HEAD"]);
    let guard = carried_parent_guard_command("origin/main", inputs.query()).unwrap();
    let run = run_step(shell, stack.clone.path(), &guard);
    assert_eq!(stack.clone(&["rev-parse", "HEAD"]), head, "{shell}");
    assert_eq!(stack.clone(&["status", "--porcelain"]), "", "{shell}");
    run
}

fn pre_restack_refs(stack: &Stack) -> String {
    stack.clone(&["for-each-ref", "--format=%(refname)", "refs/staged"])
}

/// The parent is squash-merged, and a later head is on the child whose
/// change `main` does not have. The parent's head is the old tip: one
/// commit stays behind. The later head's commit is the child's to keep,
/// though it brings more commits than the parent's, and the restack says
/// so.
#[test]
fn a_merged_head_whose_change_the_base_lacks_is_not_the_old_tip() {
    for shell in shells() {
        let stack = Stack::new();
        let late = late_head(&stack);
        stack.parent_is_squash_merged();
        let inputs = merged_only(vec![stack.merged_parent(), late.clone()]);

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/main", inputs.query()),
        );

        assert!(run.success, "{shell}: {}", run.output);
        let parent = stack.clone(&["rev-parse", "--short", &stack.parent_tip]);
        assert!(
            run.output
                .contains(&format!("Restack: 1 commit(s) up to {parent} belong")),
            "{shell}: {}",
            run.output
        );
        assert!(
            run.output
                .contains(&kept_note(&stack, &late.head_sha, "origin/main")),
            "{shell}: {}",
            run.output
        );
        assert_eq!(
            stack.child_subjects("origin/main"),
            ["child 2", "late 1", "child 1"],
            "{shell}"
        );
        assert!(stack.clone.path().join("late.txt").exists(), "{shell}");

        // Told about the later head alone, nothing stays behind and no head
        // is kept at a ref: the rebase is the plain one. Git drops the
        // parent's one commit, whose patch its squash is.
        let alone = Stack::new();
        let late = late_head(&alone);
        alone.parent_is_squash_merged();
        let inputs = merged_only(vec![late.clone()]);
        let run = run_step(
            shell,
            alone.clone.path(),
            &restack_command("origin/main", inputs.query()),
        );
        assert!(run.success, "{shell}: {}", run.output);
        assert!(
            !run.output.contains("stay behind"),
            "{shell}: {}",
            run.output
        );
        assert!(
            run.output
                .contains(&kept_note(&alone, &late.head_sha, "origin/main")),
            "{shell}: {}",
            run.output
        );
        assert_eq!(
            alone.child_subjects("origin/main"),
            ["child 2", "late 1", "child 1"],
            "{shell}"
        );
        assert_eq!(pre_restack_refs(&alone), "", "{shell}");
    }
}

/// The squash guard goes by the same test: it refuses for the parent's
/// commit and not for the later head's.
#[test]
fn the_guard_refuses_only_for_a_head_whose_change_the_base_has() {
    for shell in shells() {
        let stack = Stack::new();
        let late = late_head(&stack);
        stack.parent_is_squash_merged();
        let head = stack.clone(&["rev-parse", "HEAD"]);

        let alone = merged_only(vec![late.clone()]);
        let guard = carried_parent_guard_command("origin/main", alone.query()).unwrap();
        let run = run_step(shell, stack.clone.path(), &guard);
        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(run.output, PASSED, "{shell}");

        let both = merged_only(vec![late, stack.merged_parent()]);
        let guard = carried_parent_guard_command("origin/main", both.query()).unwrap();
        let run = run_step(shell, stack.clone.path(), &guard);
        assert!(!run.success, "{shell}: {}", run.output);
        let parent = stack.clone(&["rev-parse", "--short", &stack.parent_tip]);
        assert!(
            run.output
                .starts_with(&format!("Restack first: 1 commit(s) up to {parent} ")),
            "{shell}: {}",
            run.output
        );
        assert_eq!(stack.clone(&["rev-parse", "HEAD"]), head, "{shell}");
        assert_eq!(stack.clone(&["status", "--porcelain"]), "", "{shell}");
    }
}

/// A head whose merge into the base conflicts shows nothing, so its
/// commits are kept. Here it is the parent's first commit, an earlier head
/// of the pull request, against the squash of both: the two write one
/// line differently. The restack is the plain rebase, which stops on that
/// commit for an agent or the user to settle, and its line says that
/// nothing was shown. Nothing was left behind to get there. The guard does
/// not pass a squash over it.
#[test]
fn a_merged_head_whose_merge_with_the_base_conflicts_is_not_the_old_tip() {
    for shell in shells() {
        let stack = Stack::with_two_parent_commits();
        stack.parent_is_squash_merged();
        let earlier = MergedParentHead {
            pr_number: 100,
            branch_name: "parent".to_string(),
            head_sha: stack.clone(&["rev-parse", &format!("{}~1", stack.parent_tip)]),
        };
        let head = stack.clone(&["rev-parse", "HEAD"]);
        let inputs = merged_only(vec![earlier.clone()]);

        let run = run_guard(shell, &stack, &inputs);
        assert!(!run.success, "{shell}: {}", run.output);
        assert_eq!(
            run.output,
            rebase_first(&stack, 1, &earlier.head_sha, "origin/main"),
            "{shell}"
        );

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/main", inputs.query()),
        );
        assert!(!run.success, "{shell}: {}", run.output);
        assert!(
            !run.output.contains("stay behind"),
            "{shell}: {}",
            run.output
        );
        assert!(
            run.output
                .contains(&unshown_note(&stack, &earlier.head_sha, "origin/main")),
            "{shell}: {}",
            run.output
        );
        assert!(
            !run.output.contains("does not have all of the changes"),
            "{shell}: {}",
            run.output
        );
        assert_eq!(
            stack.clone(&["log", "-1", "--format=%s", "REBASE_HEAD"]),
            "parent 1",
            "{shell}"
        );
        assert_eq!(pre_restack_refs(&stack), "", "{shell}");
        stack.clone(&["rebase", "--abort"]);
        assert_eq!(stack.clone(&["rev-parse", "HEAD"]), head, "{shell}");

        // With the pull request's last head named as well, that one is the
        // old tip. The earlier head is under it and stays behind with it,
        // so the restack has nothing to say about keeping it, and the
        // guard's refusal is the one a restack clears.
        let inputs = merged_only(vec![earlier, stack.merged_parent()]);
        let run = run_guard(shell, &stack, &inputs);
        assert!(!run.success, "{shell}: {}", run.output);
        assert!(
            run.output.starts_with("Restack first: 2 commit(s) up to "),
            "{shell}: {}",
            run.output
        );
        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/main", inputs.query()),
        );
        assert!(run.success, "{shell}: {}", run.output);
        assert!(
            run.output.contains("Restack: 2 commit(s) up to"),
            "{shell}: {}",
            run.output
        );
        assert!(
            !run.output.contains("are kept and replayed"),
            "{shell}: {}",
            run.output
        );
        assert_eq!(stack.child_subjects("origin/main"), ["child 1"], "{shell}");
    }
}

/// The base may have moved on since the parent landed. As long as it has
/// not changed the parent's lines again, merging the parent's head into it
/// still changes nothing, and the parent's commits stay behind.
#[test]
fn a_base_that_moved_on_elsewhere_still_has_the_parents_change() {
    for shell in shells() {
        let stack = Stack::with_two_parent_commits();
        stack.squash_merge_parent_on_origin();
        commit(stack.author.path(), "later.txt", "later on main");
        stack.author(&["push", "origin", "main"]);
        stack.fetch();
        let inputs = merged_only(vec![stack.merged_parent()]);

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/main", inputs.query()),
        );

        assert!(run.success, "{shell}: {}", run.output);
        assert!(
            run.output.contains("Restack: 2 commit(s) up to"),
            "{shell}: {}",
            run.output
        );
        assert_eq!(stack.child_subjects("origin/main"), ["child 1"], "{shell}");
    }
}

/// What a squash's soft reset would stage for the child as it is: the
/// files that differ between the merge base with `origin/main` and HEAD.
fn a_squash_would_stage(stack: &Stack) -> Vec<String> {
    let merge_base = stack.clone(&["merge-base", "origin/main", "HEAD"]);
    stack
        .clone(&["diff", "--name-only", &merge_base, "HEAD"])
        .lines()
        .map(str::to_string)
        .collect()
}

/// The two ends of a squash-merged parent whose lines the base touched
/// again. `main` has all of the parent's change in both, and the merge of
/// the parent's head into it conflicts in both, so nothing is shown.
///
/// - The squash guard refuses. A squash would stage the parent's files
///   with the child's and fold the parent's change into the child's one
///   commit, with nothing said. The refusal is not "Restack first": a
///   restack leaves none of these commits behind. It says to rebase, what
///   the rebase does with them, and that nothing was squashed.
/// - The restack keeps the commits, and is the plain rebase, which stops
///   on one of the parent's. Its line for the head says that nothing was
///   shown. It does not say `main` lacks the change, which `main` has.
/// - Once the rebase is settled the way the line says, by skipping the
///   parent's commits that `main` has, the child has its own commit and
///   the guard passes.
fn the_base_touched_the_parents_lines_again(
    shell: &str,
    stack: &Stack,
    parents_files: &[&str],
    stops_on: &str,
) {
    let parent = stack.merged_parent();
    let head = stack.clone(&["rev-parse", "HEAD"]);
    let inputs = merged_only(vec![parent.clone()]);
    for file in parents_files {
        assert!(
            a_squash_would_stage(stack).contains(&file.to_string()),
            "{shell}: a squash would fold {file} in"
        );
    }

    let run = run_guard(shell, stack, &inputs);
    assert!(!run.success, "{shell}: {}", run.output);
    assert_eq!(
        run.output,
        rebase_first(stack, 2, &parent.head_sha, "origin/main"),
        "{shell}"
    );
    assert!(!run.output.contains(RESTACK_FIRST), "{shell}");
    assert!(run.output.starts_with(REBASE_FIRST), "{shell}");

    let run = run_step(
        shell,
        stack.clone.path(),
        &restack_command("origin/main", inputs.query()),
    );
    assert!(!run.success, "{shell}: {}", run.output);
    assert!(
        !run.output.contains("stay behind"),
        "{shell}: {}",
        run.output
    );
    assert!(
        run.output
            .contains(&unshown_note(stack, &parent.head_sha, "origin/main")),
        "{shell}: {}",
        run.output
    );
    // Not the line for a head whose change the base lacks.
    assert!(
        !run.output.contains("does not have all of the changes"),
        "{shell}: {}",
        run.output
    );
    assert_eq!(pre_restack_refs(stack), "", "{shell}");
    assert_eq!(
        stack.clone(&["log", "-1", "--format=%s", "REBASE_HEAD"]),
        stops_on,
        "{shell}"
    );

    // Settled as the line says: each stop is on a commit of the parent's
    // whose change `main` has, so each is skipped.
    for _ in 0..2 {
        if stack.clone.path().join(".git/rebase-merge").exists() {
            let skipped = run_step(shell, stack.clone.path(), "git rebase --skip");
            assert!(
                skipped.success || stack.clone.path().join(".git/rebase-merge").exists(),
                "{shell}: {}",
                skipped.output
            );
        }
    }
    assert!(
        !stack.clone.path().join(".git/rebase-merge").exists(),
        "{shell}: the rebase is over"
    );
    assert_ne!(stack.clone(&["rev-parse", "HEAD"]), head, "{shell}");
    assert_eq!(stack.child_subjects("origin/main"), ["child 1"], "{shell}");
    assert_eq!(a_squash_would_stage(stack), ["child.txt"], "{shell}");
    let run = run_guard(shell, stack, &inputs);
    assert!(run.success, "{shell}: {}", run.output);
    assert_eq!(run.output, PASSED, "{shell}");
}

/// The review's case. The parent appends a line to a list and is
/// squash-merged; another change then appends its own line right after
/// it. An insertion beside the parent's is enough for the merge to
/// conflict: a changelog, a lockfile, a list of migrations.
#[test]
fn a_line_added_right_after_the_parents_is_not_squashed_over() {
    for shell in shells() {
        let stack = Stack::with_a_parent_that_appends_to_a_list();
        stack.another_change_appends_after_the_parents_line();

        the_base_touched_the_parents_lines_again(
            shell,
            &stack,
            &["base.txt", "parent.txt"],
            "parent 2",
        );
    }
}

/// The base changed the parent's own line again after it took the parent's
/// change.
#[test]
fn a_base_that_changed_the_parents_lines_again_is_not_squashed_over() {
    for shell in shells() {
        let stack = Stack::with_two_parent_commits();
        stack.the_base_edits_the_parents_line_again();

        the_base_touched_the_parents_lines_again(shell, &stack, &["parent.txt"], "parent 1");
    }
}

/// A head that shows nothing is the guard's reason only while there is no
/// old tip. Here the parent's pull request head is the old tip, and a
/// later head on the child conflicts with `main`. The guard's refusal is
/// the one a restack clears, and the restack leaves the parent's commit
/// behind and says of the later head that nothing was shown.
#[test]
fn an_old_tip_goes_before_a_head_that_shows_nothing() {
    for shell in shells() {
        let stack = Stack::new();
        // Above the parent's commit on the child: a head that writes a
        // file `main` then gets with other content.
        let later = MergedParentHead {
            pr_number: 102,
            branch_name: "later".to_string(),
            head_sha: commit(stack.clone.path(), "later.txt", "later 1"),
        };
        commit(stack.clone.path(), "child-2.txt", "child 2");
        stack.squash_merge_parent_on_origin();
        commit(stack.author.path(), "later.txt", "later, on main");
        stack.author(&["push", "origin", "main"]);
        stack.fetch();
        let inputs = merged_only(vec![stack.merged_parent(), later.clone()]);

        let run = run_guard(shell, &stack, &inputs);
        assert!(!run.success, "{shell}: {}", run.output);
        let parent = stack.clone(&["rev-parse", "--short", &stack.parent_tip]);
        assert!(
            run.output
                .starts_with(&format!("Restack first: 1 commit(s) up to {parent} ")),
            "{shell}: {}",
            run.output
        );
        assert!(!run.output.contains(REBASE_FIRST), "{shell}");

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/main", inputs.query()),
        );
        assert!(
            run.output
                .contains(&format!("Restack: 1 commit(s) up to {parent} belong")),
            "{shell}: {}",
            run.output
        );
        assert!(
            run.output
                .contains(&unshown_note(&stack, &later.head_sha, "origin/main")),
            "{shell}: {}",
            run.output
        );
        // The replay stops on the later head's commit, which is the
        // child's to settle.
        assert!(!run.success, "{shell}: {}", run.output);
        assert_eq!(
            stack.clone(&["log", "-1", "--format=%s", "REBASE_HEAD"]),
            "later 1",
            "{shell}"
        );
    }
}

/// The base took the parent's change and then reverted it. The change is
/// not on the base, so the parent's commits are kept: the guard passes and
/// the rebase replays them, which puts the change back on the child. The
/// restack says which head it kept, so that is on screen.
#[test]
fn a_base_that_reverted_the_parents_change_does_not_have_it() {
    for shell in shells() {
        let stack = Stack::with_two_parent_commits();
        stack.squash_merge_parent_on_origin();
        stack.author(&["revert", "--no-edit", "HEAD"]);
        stack.author(&["push", "origin", "main"]);
        stack.fetch();
        let inputs = merged_only(vec![stack.merged_parent()]);

        let guard = carried_parent_guard_command("origin/main", inputs.query()).unwrap();
        let run = run_step(shell, stack.clone.path(), &guard);
        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(run.output, PASSED, "{shell}");

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/main", inputs.query()),
        );
        assert!(run.success, "{shell}: {}", run.output);
        assert!(
            !run.output.contains("stay behind"),
            "{shell}: {}",
            run.output
        );
        assert!(
            run.output
                .contains(&kept_note(&stack, &stack.parent_tip, "origin/main")),
            "{shell}: {}",
            run.output
        );
        assert_eq!(
            stack.child_subjects("origin/main"),
            ["child 1", "parent 2", "parent 1"],
            "{shell}"
        );
        assert_eq!(pre_restack_refs(&stack), "", "{shell}");
    }
}
