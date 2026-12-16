//! What a restack keeps of the branch it rewrites: the head it had, at a
//! ref, and in its output the commits it leaves behind and the command
//! that puts the branch back. Under `sh` and `dash`, on scratch
//! repositories.

use super::*;

/// The refs a restack keeps heads at, in the clone, as `<ref> <commit>`.
fn kept_refs(stack: &Stack) -> Vec<String> {
    stack
        .clone(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/staged",
        ])
        .lines()
        .map(str::to_string)
        .collect()
}

/// The parent has two commits on origin and the child is on top of both.
/// The second is then taken off the parent, because it belongs in the
/// child, and the parent is force-pushed. Returns the stack, the commit
/// that was taken off, and the child's head.
fn a_commit_moved_from_the_parent_to_the_child() -> (Stack, String, String) {
    let stack = Stack::with_two_parent_commits();
    let moved = stack.parent_tip.clone();
    stack.author(&["reset", "--hard", "HEAD~1"]);
    stack.author(&["push", "--force", "origin", "parent"]);
    stack.fetch();
    let head = stack.clone(&["rev-parse", "child"]);
    (stack, moved, head)
}

/// A commit that was once the parent's tip and is no longer on the parent
/// reads as one the parent dropped. It may be one that was moved to the
/// child on purpose, and git cannot tell the two apart. The restack leaves
/// it behind either way, so it first keeps the branch as it was, and its
/// output names the commit and the command that puts the branch back.
/// Running that command restores the commit.
#[test]
fn a_restack_keeps_the_branch_as_it_was_and_names_what_it_leaves_behind() {
    for shell in shells() {
        let (stack, moved, head) = a_commit_moved_from_the_parent_to_the_child();
        assert_eq!(
            stack.child_subjects("origin/parent"),
            ["child 1", "parent 2"],
            "{shell}: the child holds the moved commit"
        );

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/parent", stacked().query()),
        );

        assert!(run.success, "{shell}: {}", run.output);
        // The guess: the moved commit is gone from the child.
        assert_eq!(
            stack.child_subjects("origin/parent"),
            ["child 1"],
            "{shell}"
        );
        assert!(!stack.child_has(&moved), "{shell}");

        // The head from before is kept at the ref named after the branch.
        assert_eq!(
            kept_refs(&stack),
            [format!("refs/staged/pre-restack/child {head}")],
            "{shell}"
        );
        // The output names the commit left behind and how to get it back.
        let short = stack.clone(&["rev-parse", "--short", &moved]);
        let report = format!(
            concat!(
                "Restack: 1 commit(s) up to {short} belong to the parent of this branch and stay behind. ",
                "The commits after it are replayed onto origin/parent.\n",
                "The commits that stay behind:\n",
                "  {short} parent 2\n",
                "This branch as it was before the restack, with those commits, is kept at ",
                "refs/staged/pre-restack/child. To put it back: git reset --hard {head}\n\n",
            ),
            short = short,
            head = head
        );
        assert!(run.output.contains(&report), "{shell}: {}", run.output);
        // Said before the rebase's own output, so a rebase that stops still
        // has it.
        assert!(
            run.output.find(&report).unwrap() < run.output.find("Merge commits in").unwrap(),
            "{shell}: {}",
            run.output
        );

        // The printed command, run as printed, puts the commit back.
        let restore = run_step(
            shell,
            stack.clone.path(),
            &format!("git reset --hard {head}"),
        );
        assert!(restore.success, "{shell}: {}", restore.output);
        assert_eq!(
            stack.child_subjects("origin/parent"),
            ["child 1", "parent 2"],
            "{shell}"
        );
        assert!(stack.child_has(&moved), "{shell}");
    }
}

/// Every commit left behind is listed, newest first, and the next restack
/// of the branch writes over the ref.
#[test]
fn every_commit_left_behind_is_listed_and_the_ref_follows_the_latest_restack() {
    let stack = Stack::with_two_parent_commits();
    stack.parent_is_squash_merged();
    let first_head = stack.clone(&["rev-parse", "child"]);
    let inputs = merged_only(vec![stack.merged_parent()]);

    let run = run_step(
        "sh",
        stack.clone.path(),
        &restack_command("origin/main", inputs.query()),
    );

    assert!(run.success, "{}", run.output);
    let first = stack.clone(&["rev-parse", "--short", &format!("{}~1", stack.parent_tip)]);
    let second = stack.clone(&["rev-parse", "--short", &stack.parent_tip]);
    assert!(
        run.output.contains(&format!(
            "The commits that stay behind:\n  {second} parent 2\n  {first} parent 1\nThis branch as it was"
        )),
        "{}",
        run.output
    );
    assert_eq!(
        kept_refs(&stack),
        [format!("refs/staged/pre-restack/child {first_head}")]
    );

    // Put back and restacked again from another commit: one ref, the
    // newer head.
    stack.clone(&["reset", "--hard", &first_head]);
    let second_head = commit(stack.clone.path(), "child-2.txt", "child 2");
    let run = run_step(
        "sh",
        stack.clone.path(),
        &restack_command("origin/main", inputs.query()),
    );
    assert!(run.success, "{}", run.output);
    assert_eq!(
        kept_refs(&stack),
        [format!("refs/staged/pre-restack/child {second_head}")]
    );
}

/// A restack that leaves nothing behind writes no ref: a parent that only
/// gained commits, and a branch that was already restacked.
#[test]
fn a_restack_that_leaves_nothing_behind_keeps_no_ref() {
    for shell in shells() {
        let stack = Stack::new();
        stack.parent_gains_a_commit();
        let command = restack_command("origin/parent", stacked().query());

        let run = run_step(shell, stack.clone.path(), &command);
        assert!(run.success, "{shell}: {}", run.output);
        assert!(kept_refs(&stack).is_empty(), "{shell}");
        assert!(
            !run.output.contains("stay behind"),
            "{shell}: {}",
            run.output
        );

        // Rewritten, restacked, then restacked again with nothing to leave.
        let amended = Stack::new();
        amended.parent_is_amended();
        let head = amended.clone(&["rev-parse", "child"]);
        assert!(run_step(shell, amended.clone.path(), &command).success);
        let kept = [format!("refs/staged/pre-restack/child {head}")];
        assert_eq!(kept_refs(&amended), kept, "{shell}");
        let again = run_step(shell, amended.clone.path(), &command);
        assert!(again.success, "{shell}: {}", again.output);
        assert!(
            !again.output.contains("stay behind"),
            "{shell}: {}",
            again.output
        );
        assert_eq!(kept_refs(&amended), kept, "{shell}");
    }
}

/// Git refuses `refs/x/child` while `refs/x/child/old` exists, and the ref
/// of a branch that has since been deleted stays in the clone. The head is
/// then kept by its commit id, and the output names that ref.
#[test]
fn a_head_whose_ref_cannot_be_written_is_kept_by_commit() {
    for shell in shells() {
        let (stack, moved, head) = a_commit_moved_from_the_parent_to_the_child();
        // What a restack of a branch named `child/old` left behind.
        let in_the_way = format!("refs/staged/pre-restack/child/old {moved}");
        stack.clone(&["update-ref", "refs/staged/pre-restack/child/old", &moved]);

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/parent", stacked().query()),
        );

        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(
            stack.child_subjects("origin/parent"),
            ["child 1"],
            "{shell}"
        );
        let by_commit = format!("refs/staged/pre-restack-at/{head}");
        assert_eq!(
            kept_refs(&stack),
            [format!("{by_commit} {head}"), in_the_way],
            "{shell}"
        );
        assert!(
            run.output.contains(&format!(
                "is kept at {by_commit}. To put it back: git reset --hard {head}\n"
            )),
            "{shell}: {}",
            run.output
        );
    }
}

/// A detached HEAD has no branch to name the ref after. It goes by `HEAD`,
/// which git allows no branch to be called.
#[test]
fn a_detached_head_is_kept_under_head() {
    let (stack, _, head) = a_commit_moved_from_the_parent_to_the_child();
    stack.clone(&["checkout", "--detach", "child"]);

    let run = run_step(
        "sh",
        stack.clone.path(),
        &restack_command("origin/parent", stacked().query()),
    );

    assert!(run.success, "{}", run.output);
    assert_eq!(
        kept_refs(&stack),
        [format!("refs/staged/pre-restack/HEAD {head}")]
    );
    assert_ne!(stack.clone(&["rev-parse", "HEAD"]), head);
}

/// When the head cannot be kept anywhere, nothing is rebased: the commits
/// a restack leaves behind are on no branch afterwards.
#[test]
fn a_restack_that_cannot_keep_the_head_does_not_rebase() {
    for shell in shells() {
        let (stack, moved, head) = a_commit_moved_from_the_parent_to_the_child();
        // Both places are taken by a ref that is in the way.
        stack.clone(&["update-ref", "refs/staged/pre-restack/child/old", &moved]);
        stack.clone(&[
            "update-ref",
            &format!("refs/staged/pre-restack-at/{head}/old"),
            &moved,
        ]);

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/parent", stacked().query()),
        );

        assert!(!run.success, "{shell}: {}", run.output);
        assert!(
            run.output.contains(&format!(
                "staged-rebase: cannot keep this branch as it is at refs/staged/pre-restack-at/{head} before the restack, so nothing was rebased: "
            )),
            "{shell}: {}",
            run.output
        );
        assert_eq!(stack.clone(&["rev-parse", "child"]), head, "{shell}");
        assert!(stack.child_has(&moved), "{shell}");
        assert!(
            !stack.clone.path().join(".git/rebase-merge").exists(),
            "{shell}: no rebase was started"
        );
    }
}

/// The two prefixes the command writes under are the ones the module
/// names, and the plain command writes no ref at all.
#[test]
fn only_a_restack_names_the_recovery_refs() {
    let restack = restack_command("origin/parent", stacked().query());
    assert!(restack.contains(&format!(
        "recover_ref=\"{PRE_RESTACK_REF_PREFIX}$restack_branch\""
    )));
    assert!(restack.contains(&format!(
        "recover_ref=\"{PRE_RESTACK_REF_BY_COMMIT_PREFIX}$old_head\""
    )));
    assert_eq!(PRE_RESTACK_REF_PREFIX, "refs/staged/pre-restack/");

    let plain = rebase_preserving_merge_edits_command("origin/parent");
    assert!(!plain.contains("git update-ref"));
    assert!(!plain.contains("refs/staged"));
    // Nor does the squash guard, which changes nothing.
    let guard = carried_parent_guard_command("origin/parent", stacked().query()).unwrap();
    assert!(!guard.contains("update-ref"));
}
