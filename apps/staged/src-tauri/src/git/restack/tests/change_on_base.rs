//! A merged pull request's head is the old tip of a restack only when the
//! base already has the change of the commits up to it.
//!
//! The heads a restack is told about come from the store's rows, which say
//! where a pull request was meant to go and not what reached the base
//! (`stack::git_flag_inputs`). So a head on the branch, with commits the
//! base lacks, is only a candidate. It is taken when merging it into the
//! base gives the base's own tree ([`CHANGE_IS_ON_BASE`]). When the merge
//! changes something, or conflicts, the commits are kept and replayed.

use super::*;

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
/// line differently. The guard passes, and the restack is the plain rebase,
/// which stops on that commit for an agent or the user to settle. Nothing
/// was left behind to get there.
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

        let guard = carried_parent_guard_command("origin/main", inputs.query()).unwrap();
        let run = run_step(shell, stack.clone.path(), &guard);
        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(run.output, PASSED, "{shell}");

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
                .contains(&kept_note(&stack, &earlier.head_sha, "origin/main")),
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
        // so the restack has nothing to say about keeping it.
        let inputs = merged_only(vec![earlier, stack.merged_parent()]);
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

/// The limit of the test, pinned: once the base has changed the parent's
/// own lines again, the merge conflicts and cannot show that the base has
/// them. The parent's commits are then kept, the guard passes, and the
/// rebase stops on the first of them. That is the safe side: a conflict to
/// settle, where a wrong answer the other way would lose commits.
#[test]
fn a_base_that_changed_the_parents_lines_again_cannot_show_it_has_them() {
    for shell in shells() {
        let stack = Stack::with_two_parent_commits();
        stack.squash_merge_parent_on_origin();
        commit(stack.author.path(), "parent.txt", "parent 3, on main");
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
        assert!(!run.success, "{shell}: {}", run.output);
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
        assert_eq!(pre_restack_refs(&stack), "", "{shell}");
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
