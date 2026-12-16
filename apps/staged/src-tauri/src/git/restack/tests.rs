//! The restack command and the squash guard: their text, and what they do
//! to a stacked branch in scratch repositories, under `sh` and `dash`.

use std::fs;

use super::super::stack_flags::{MergedParentHead, StackFlagsInputs};
use super::*;
use crate::test_utils::stack_repos::{commit, run_step, shells, Stack};

mod change_on_base;
mod recovery;

/// What a restack has where a rebase has `"$onto"` and `$onto`.
const RESTACK_TARGET: &str = "${replay_from:+--onto \"$onto\"} \"${replay_from:-$onto}\"";
const RESTACK_FROM: &str = "${replay_from:-$onto}";

fn stacked() -> StackFlagsInputs {
    StackFlagsInputs {
        stacked: true,
        merged_parents: Vec::new(),
    }
}

fn merged_only(heads: Vec<MergedParentHead>) -> StackFlagsInputs {
    StackFlagsInputs {
        stacked: false,
        merged_parents: heads,
    }
}

fn merged(pr_number: u64, seed: char) -> MergedParentHead {
    MergedParentHead {
        pr_number,
        branch_name: format!("merged-{pr_number}"),
        head_sha: seed.to_string().repeat(40),
    }
}

/// Today's rebase command, as the tree had it before restack existed.
fn todays_rebase_onto_origin_main() -> &'static str {
    include_str!("fixtures/rebase_onto_origin_main.txt")
        .strip_suffix('\n')
        .expect("the fixture ends with one newline")
}

/// The command a branch that is stacked on nothing gets has not changed by
/// a byte: not the plain builder's, and not the restack builder's for a
/// query that asks nothing. The fixture was written from the tree before
/// this change.
#[test]
fn a_branch_stacked_on_nothing_gets_todays_rebase_command_byte_for_byte() {
    let today = todays_rebase_onto_origin_main();

    assert_eq!(rebase_preserving_merge_edits_command("origin/main"), today);
    assert_eq!(
        restack_command("origin/main", StackFlagsQuery::default()),
        today
    );
    assert!(!today.contains("--onto"));
    assert!(!today.contains("old_tip"));
    assert!(!today.contains("--fork-point"));
}

/// A query that asks nothing gets no guard and no paragraph either.
#[test]
fn a_branch_stacked_on_nothing_gets_no_guard_and_no_note() {
    let nothing = StackFlagsQuery::default();

    assert_eq!(carried_parent_guard_command("origin/main", nothing), None);
    assert_eq!(restack_by_hand_note("origin/main", nothing), "");
    assert_eq!(squash_by_hand_note("origin/main", nothing), "");
}

/// With an upstream the rebase is `--onto`, and the merge commits looked at
/// are the ones after the upstream. Nothing else differs: taking the old
/// tip statements out and putting the plain words back gives the plain
/// command.
#[test]
fn a_restack_is_the_rebase_command_replaying_from_the_old_tip() {
    let inputs = StackFlagsInputs {
        stacked: true,
        merged_parents: vec![merged(7, 'a')],
    };
    let restack = restack_command("origin/parent", inputs.query());
    let plain = rebase_preserving_merge_edits_command("origin/parent");

    assert_ne!(restack, plain);
    assert!(
        restack.contains(&format!("exec git rebase --signoff {RESTACK_TARGET}; fi")),
        "{restack}"
    );
    assert!(
        restack.contains(&format!("--no-autosquash {RESTACK_TARGET} 2>&1")),
        "{restack}"
    );
    assert!(
        restack.contains(&format!(
            "git rev-list --reverse --topo-order --merges \"{RESTACK_FROM}..HEAD\""
        )),
        "{restack}"
    );
    assert!(
        restack.contains(&format!("--not \"{RESTACK_FROM}\"")),
        "{restack}"
    );
    // What the rebased branch holds is still listed against the new base.
    assert!(restack.contains("git log --reverse --format='  %h %s' \"$onto..HEAD\""));

    // One line, like the plain command: it travels as one argv element.
    assert!(!restack.contains(['\n', '\r', '\t']), "{restack}");

    let statements = restack_statements(inputs.query());
    // The lookup, then the head kept, then the heads whose commits are
    // kept, those the base lacks and those that showed nothing, then the
    // report that names the old tip.
    let lookup = find_old_tip_statements(inputs.query());
    assert_eq!(statements[..lookup.len()], lookup[..]);
    assert_eq!(
        statements[lookup.len()..],
        [
            FIND_REPLAY_FROM.to_string(),
            keep_old_head_statement(),
            REPORT_KEPT_HEADS.to_string(),
            REPORT_UNSHOWN_HEADS.to_string(),
            REPORT_OLD_TIP.to_string()
        ]
    );
    let inserted = format!("; {}", statements.join("; "));
    assert_eq!(restack.matches(&inserted).count(), 1);
    // The old tip is looked for after `$onto` and HEAD are known to
    // resolve, and before anything reads the range.
    let found = restack.find(&inserted).unwrap();
    assert!(restack[..found].ends_with("fail \"cannot resolve HEAD\""));
    assert!(restack[found + inserted.len()..].starts_with("; merges=$("));

    let undone = restack
        .replace(&inserted, "")
        .replace(RESTACK_TARGET, "\"$onto\"")
        .replace(RESTACK_FROM, "$onto");
    assert_eq!(undone, plain);
}

/// The lookup reads the fork point only for a branch whose base is a stack
/// parent, and names only commit ids, in pull request order, capped.
#[test]
fn the_old_tip_lookup_asks_what_the_query_asks() {
    let only_stacked = find_old_tip_statements(stacked().query()).join("; ");
    assert!(only_stacked.contains("git merge-base --fork-point \"$onto\" HEAD"));
    assert!(!only_stacked.contains("merged_head"));

    let mut not_an_id = merged(3, 'c');
    not_an_id.head_sha = "$(touch nope)".to_string();
    let heads = merged_only(vec![merged(9, 'b'), not_an_id, merged(2, 'a')]);
    let only_merged = find_old_tip_statements(heads.query()).join("; ");
    assert!(!only_merged.contains("--fork-point"));
    assert!(
        only_merged.contains(&format!(
            "for merged_head in {} {}; do",
            "a".repeat(40),
            "b".repeat(40)
        )),
        "{only_merged}"
    );
    assert!(!only_merged.contains("nope"));
    // A head is taken for the old tip only where the merge of the head
    // into the base came out clean and gave the base's own tree. A clean
    // merge that gave another tree keeps the head, and a merge that did
    // not come out clean puts it with the heads that showed nothing.
    assert!(
        only_merged.contains(&format!(
            "if [ \"$n\" -gt \"$carried\" ]; then {CLASSIFY_MERGED_HEAD}; fi"
        )),
        "{only_merged}"
    );
    assert_eq!(only_merged.matches("old_tip=$merged_head").count(), 1);
    assert_eq!(
        CLASSIFY_MERGED_HEAD,
        "if [ -n \"$onto_tree\" ] && merged_tree=$(git merge-tree --write-tree --no-messages \"$onto\" \"$merged_head\" 2>/dev/null); then if [ \"$merged_tree\" = \"$onto_tree\" ]; then old_tip=$merged_head; carried=$n; else kept_heads=\"$kept_heads $merged_head\"; fi; else unshown_heads=\"$unshown_heads $merged_head\"; if [ \"$n\" -gt \"$unshown\" ]; then unshown_tip=$merged_head; unshown=$n; fi; fi"
    );
    assert!(only_merged.contains(
        "onto_tree=$(git rev-parse --verify --quiet \"$onto^{tree}\" 2>/dev/null) || onto_tree=''"
    ));

    let many = merged_only(
        (0..MAX_MERGED_PARENTS as u64 + 5)
            .map(|number| MergedParentHead {
                pr_number: number,
                branch_name: format!("merged-{number}"),
                head_sha: format!("{number:040x}"),
            })
            .collect(),
    );
    assert_eq!(merged_heads(many.query()).len(), MAX_MERGED_PARENTS);

    // Nothing but unusable ids: the statements find no old tip.
    let mut unusable = merged(1, 'a');
    unusable.head_sha = "main".to_string();
    assert_eq!(
        find_old_tip_statements(merged_only(vec![unusable]).query()),
        [
            "old_tip=''",
            "carried=0",
            "kept_heads=''",
            "unshown_heads=''",
            "unshown_tip=''",
            "unshown=0"
        ]
    );
}

/// The parent is amended and force-pushed. A rebase replays the commit the
/// parent dropped on top of its rewrite and stops on the conflict. The
/// restack replays the child's own commits and nothing else.
#[test]
fn a_child_of_an_amended_parent_keeps_only_its_own_commits() {
    for shell in shells() {
        let stack = Stack::new();
        commit(stack.clone.path(), "child-2.txt", "child 2");
        let amended = stack.parent_is_amended();

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/parent", stacked().query()),
        );

        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(
            stack.child_subjects("origin/parent"),
            ["child 2", "child 1"],
            "{shell}"
        );
        assert!(!stack.child_has(&stack.parent_tip), "{shell}");
        assert!(stack.child_has(&amended), "{shell}");
        assert_eq!(
            fs::read_to_string(stack.clone.path().join("parent.txt")).unwrap(),
            "amended\n",
            "{shell}"
        );
        let short = stack.clone(&["rev-parse", "--short", &stack.parent_tip]);
        assert!(
            run.output.contains(&format!(
                "Restack: 1 commit(s) up to {short} belong to the parent of this branch and stay behind. The commits after it are replayed onto origin/parent."
            )),
            "{shell}: {}",
            run.output
        );
        // Signed off, as every rebase Staged runs is.
        let bodies = stack.clone(&["log", "--format=%b", "origin/parent..child"]);
        assert_eq!(bodies.matches("Signed-off-by: Test").count(), 2, "{shell}");
    }

    // What the same branch got from the rebase before.
    let stack = Stack::new();
    stack.parent_is_amended();
    let run = run_step(
        "sh",
        stack.clone.path(),
        &rebase_preserving_merge_edits_command("origin/parent"),
    );
    assert!(!run.success, "{}", run.output);
    assert_eq!(
        stack.clone(&["log", "-1", "--format=%s", "REBASE_HEAD"]),
        "parent 1"
    );
}

/// The parent is squash-merged and the child retargeted onto `main`. The
/// old tip is the head of the parent's merged pull request, which is all
/// the store knows of it: the parent's branch is gone from origin, and
/// `main` has no reflog entry that names it.
#[test]
fn a_child_of_a_squash_merged_parent_is_restacked_from_its_pull_request_head() {
    for shell in shells() {
        let stack = Stack::with_two_parent_commits();
        stack.parent_is_squash_merged();
        let inputs = merged_only(vec![stack.merged_parent()]);

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/main", inputs.query()),
        );

        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(stack.child_subjects("origin/main"), ["child 1"], "{shell}");
        assert!(!stack.child_has(&stack.parent_tip), "{shell}");
        assert!(
            run.output.contains("Restack: 2 commit(s) up to"),
            "{shell}: {}",
            run.output
        );
        // The parent's change is there once, from its squash.
        assert_eq!(
            stack.clone(&["log", "--format=%s", "child", "--", "parent.txt"]),
            "parent (#101)",
            "{shell}"
        );

        // The rebase this replaces replays the parent's two commits as
        // well. The squash is neither of them, so git does not drop them as
        // already applied, and the first one conflicts with it.
        let plain = Stack::with_two_parent_commits();
        plain.parent_is_squash_merged();
        let run = run_step(
            shell,
            plain.clone.path(),
            &rebase_preserving_merge_edits_command("origin/main"),
        );
        assert!(!run.success, "{shell}: {}", run.output);
        assert_eq!(
            plain.clone(&["log", "-1", "--format=%s", "REBASE_HEAD"]),
            "parent 1",
            "{shell}"
        );
    }
}

/// The parent only gained commits. There is no old tip, and the restack
/// command does what the rebase command does: the same commits on the same
/// tree, and no word about a restack.
#[test]
fn a_parent_that_only_gained_commits_is_rebased_as_before() {
    for shell in shells() {
        let restacked = Stack::new();
        restacked.parent_gains_a_commit();
        let run = run_step(
            shell,
            restacked.clone.path(),
            &restack_command("origin/parent", stacked().query()),
        );
        assert!(run.success, "{shell}: {}", run.output);
        assert!(!run.output.contains("Restack"), "{shell}: {}", run.output);

        let rebased = Stack::new();
        rebased.parent_gains_a_commit();
        let plain = run_step(
            shell,
            rebased.clone.path(),
            &rebase_preserving_merge_edits_command("origin/parent"),
        );
        assert!(plain.success, "{shell}: {}", plain.output);

        assert_eq!(
            restacked.child_subjects("origin/parent"),
            rebased.child_subjects("origin/parent"),
            "{shell}"
        );
        assert_eq!(restacked.child_subjects("origin/parent"), ["child 1"]);
        assert_eq!(
            restacked.clone(&["rev-parse", "child^{tree}"]),
            rebased.clone(&["rev-parse", "child^{tree}"]),
            "{shell}"
        );
        // Both print the same first line, which names the range.
        assert_eq!(
            run.output.lines().next(),
            plain.output.lines().next(),
            "{shell}"
        );
    }
}

/// With no reflog for the parent and no merged head on the branch, nothing
/// says where the parent's commits end. The restack command is then the
/// rebase it replaced: it replays the commit the parent dropped, and stops
/// on it as before. A merged head the clone does not have is not an error.
#[test]
fn with_no_old_tip_known_the_restack_is_the_rebase_it_replaced() {
    for shell in shells() {
        let stack = Stack::new();
        stack.parent_is_amended();
        let reflog = stack
            .clone
            .path()
            .join(".git/logs/refs/remotes/origin/parent");
        fs::remove_file(&reflog).unwrap();
        let inputs = StackFlagsInputs {
            stacked: true,
            merged_parents: vec![merged(5, 'e')],
        };

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/parent", inputs.query()),
        );

        assert!(!run.success, "{shell}: {}", run.output);
        assert!(!run.output.contains("Restack"), "{shell}: {}", run.output);
        assert_eq!(
            stack.clone(&["log", "-1", "--format=%s", "REBASE_HEAD"]),
            "parent 1",
            "{shell}"
        );
    }
}

/// A merge commit above the old tip that carries hand edits is linearised
/// by a restack as by a rebase: the edits come through as their own commit.
///
/// The parent gains `parent 2`, the child merges it with a hand edit, and
/// the parent's `parent 2` is then amended. The old tip is `parent 2` as
/// the child merged it.
#[test]
fn a_restack_keeps_the_hand_edits_of_a_merge_above_the_old_tip() {
    for shell in shells() {
        let stack = Stack::new();
        let parent_2 = stack.parent_gains_a_commit();
        stack.clone(&["merge", "--no-ff", "--no-commit", "origin/parent"]);
        fs::write(
            stack.clone.path().join("hand-edit.txt"),
            "typed in the merge\n",
        )
        .unwrap();
        stack.clone(&["add", "."]);
        stack.clone(&["commit", "-m", "Merge parent into child"]);
        let merge_short = stack.clone(&["rev-parse", "--short", "HEAD"]);
        commit(stack.clone.path(), "child-2.txt", "child 2");

        fs::write(stack.author.path().join("parent-2.txt"), "amended\n").unwrap();
        stack.author(&["commit", "-a", "--amend", "-m", "parent 2, amended"]);
        stack.author(&["push", "--force", "origin", "parent"]);
        stack.fetch();

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/parent", stacked().query()),
        );

        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(
            stack.child_subjects("origin/parent"),
            [
                "child 2".to_string(),
                format!("Preserve hand edits from merge {merge_short}"),
                "child 1".to_string(),
            ],
            "{shell}: {}",
            run.output
        );
        assert!(!stack.child_has(&parent_2), "{shell}");
        assert_eq!(
            fs::read_to_string(stack.clone.path().join("hand-edit.txt")).unwrap(),
            "typed in the merge\n",
            "{shell}"
        );
        assert_eq!(
            fs::read_to_string(stack.clone.path().join("parent-2.txt")).unwrap(),
            "amended\n",
            "{shell}"
        );
        assert!(
            run.output.contains("1 merge commit(s) linearised"),
            "{shell}: {}",
            run.output
        );
    }
}

/// The parent was squash-merged, and the child then merged `main` in, as
/// GitHub's "Update branch" does. `main`'s commits up to that merge are now
/// above the old tip on the child. They are on `main`, so a rebase must not
/// replay them: `main` has since changed the line one of them changed, and
/// replaying it would stop there. The restack replays the child's own two
/// commits and nothing else.
#[test]
fn a_restack_does_not_replay_the_base_commits_the_branch_merged_in() {
    for shell in shells() {
        let stack = Stack::with_two_parent_commits();
        stack.squash_merge_parent_on_origin();
        commit(stack.author.path(), "base.txt", "main 1");
        stack.author(&["push", "origin", "main"]);
        stack.fetch();
        stack.clone(&["merge", "--no-ff", "-m", "Merge main", "origin/main"]);
        commit(stack.clone.path(), "child-2.txt", "child 2");
        let main_2 = commit(stack.author.path(), "base.txt", "main 2");
        stack.author(&["push", "origin", "main"]);
        stack.fetch();
        let inputs = merged_only(vec![stack.merged_parent()]);

        let run = run_step(
            shell,
            stack.clone.path(),
            &restack_command("origin/main", inputs.query()),
        );

        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(
            stack.child_subjects("origin/main"),
            ["child 2", "child 1"],
            "{shell}: {}",
            run.output
        );
        assert!(stack.child_has(&main_2), "{shell}");
        assert!(!stack.child_has(&stack.parent_tip), "{shell}");
        assert_eq!(
            fs::read_to_string(stack.clone.path().join("base.txt")).unwrap(),
            "main 2\n",
            "{shell}"
        );
        assert!(
            run.output.contains("Restack: 2 commit(s) up to"),
            "{shell}: {}",
            run.output
        );
        assert!(
            run.output.contains("1 pure automatic merge(s) dropped"),
            "{shell}: {}",
            run.output
        );
        // The commit the replay started from is on no ref. The one ref that
        // still has the parent's commits is the branch as it was.
        assert_eq!(
            stack.clone(&[
                "for-each-ref",
                "--format=%(refname)",
                "--contains",
                &stack.parent_tip
            ]),
            "refs/staged/pre-restack/child",
            "{shell}"
        );
    }
}

/// The guard refuses a branch that carries its parent's commits, with the
/// words the squash is failed with, and touches nothing.
#[test]
fn the_guard_refuses_a_branch_that_carries_its_parents_commits() {
    for shell in shells() {
        let amended = Stack::new();
        amended.parent_is_amended();
        let head = amended.clone(&["rev-parse", "HEAD"]);
        let guard = carried_parent_guard_command("origin/parent", stacked().query()).unwrap();

        let run = run_step(shell, amended.clone.path(), &guard);

        assert!(!run.success, "{shell}: {}", run.output);
        let short = amended.clone(&["rev-parse", "--short", &amended.parent_tip]);
        assert_eq!(
            run.output,
            format!(
                "Restack first: 1 commit(s) up to {short} on this branch belong to its parent, and a squash would fold them into the one commit it makes. Rebase this branch, which leaves them behind, then squash.\n"
            ),
            "{shell}"
        );
        assert!(run.output.starts_with(RESTACK_FIRST));
        assert_eq!(amended.clone(&["rev-parse", "HEAD"]), head, "{shell}");
        assert_eq!(amended.clone(&["status", "--porcelain"]), "", "{shell}");

        let squashed = Stack::new();
        squashed.parent_is_squash_merged();
        let inputs = merged_only(vec![squashed.merged_parent()]);
        let guard = carried_parent_guard_command("origin/main", inputs.query()).unwrap();
        let run = run_step(shell, squashed.clone.path(), &guard);
        assert!(!run.success, "{shell}: {}", run.output);
        assert!(run.output.starts_with("Restack first: 1 commit(s) up to "));
    }
}

/// The guard passes a branch that carries nothing of its parent: an intact
/// stack, a parent that only gained commits, a branch already restacked,
/// and a merged head that is not on the branch or not in the clone.
#[test]
fn the_guard_passes_a_branch_that_has_only_its_own_commits() {
    const PASSED: &str = "No commits of a parent on this branch.\n";
    for shell in shells() {
        let guard = carried_parent_guard_command("origin/parent", stacked().query()).unwrap();

        let intact = Stack::new();
        let run = run_step(shell, intact.clone.path(), &guard);
        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(run.output, PASSED, "{shell}");

        intact.parent_gains_a_commit();
        let run = run_step(shell, intact.clone.path(), &guard);
        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(run.output, PASSED, "{shell}");

        let restacked = Stack::new();
        restacked.parent_is_amended();
        let restack = restack_command("origin/parent", stacked().query());
        assert!(run_step(shell, restacked.clone.path(), &restack).success);
        let run = run_step(shell, restacked.clone.path(), &guard);
        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(run.output, PASSED, "{shell}");

        // The parent was merged with a merge commit, so `main` has its head;
        // and a head this clone never fetched.
        let merged_in = Stack::new();
        merged_in.author(&["checkout", "main"]);
        merged_in.author(&["merge", "--no-ff", "parent", "-m", "Merge parent (#101)"]);
        merged_in.author(&["push", "origin", "main"]);
        merged_in.fetch();
        let inputs = merged_only(vec![merged_in.merged_parent(), merged(6, 'f')]);
        let guard = carried_parent_guard_command("origin/main", inputs.query()).unwrap();
        let run = run_step(shell, merged_in.clone.path(), &guard);
        assert!(run.success, "{shell}: {}", run.output);
        assert_eq!(run.output, PASSED, "{shell}");
    }
}

/// The paragraph for an agent that rebases by hand names what the command
/// would have looked at, and the rebase to run with what it finds.
#[test]
fn the_by_hand_note_names_where_the_old_tip_is_found() {
    let only_stacked = restack_by_hand_note("origin/parent", stacked().query());
    assert!(only_stacked.starts_with(" This branch may carry commits"));
    assert!(only_stacked.contains("`git merge-base --fork-point origin/parent HEAD`"));
    assert!(only_stacked.contains("`git rebase --signoff --onto origin/parent <that commit>`"));
    assert!(!only_stacked.contains("merged pull request head"));
    // The agent keeps the branch as it was before it leaves commits behind,
    // and reports them, as the command does.
    let keep = only_stacked
        .find("`git update-ref refs/staged/pre-restack/<this branch's name> HEAD`")
        .expect("the note says to keep the head");
    assert!(keep < only_stacked.find("`git rebase --signoff --onto").unwrap());
    assert!(only_stacked.contains("`git log --oneline origin/parent..<that commit>`"));
    assert!(only_stacked.contains("`git reset --hard <the branch's head from before the rebase>`"));

    let heads = merged_only(vec![merged(9, 'b'), merged(2, 'a')]);
    let only_merged = restack_by_hand_note("origin/main", heads.query());
    assert!(!only_merged.contains("--fork-point"));
    assert!(
        only_merged.contains(&format!(
            "a merged pull request head among `{}`, `{}` that is an ancestor of HEAD",
            "a".repeat(40),
            "b".repeat(40)
        )),
        "{only_merged}"
    );

    // The agent makes the command's check before it takes a head.
    assert!(
        only_merged.contains(
            "and whose changes `origin/main` already has (`git merge-tree --write-tree --no-messages origin/main <head>` prints exactly what `git rev-parse origin/main^{tree}` prints, and nothing else)"
        ),
        "{only_merged}"
    );

    // A head whose merge conflicts shows nothing: the agent keeps its
    // commits, and skips one the base turns out to have.
    assert!(
        only_merged.ends_with(
            " If there is none, rebase as usual. A merged pull request head that is an ancestor of HEAD and has commits `origin/main` lacks, and for which that `git merge-tree` exits with a status other than 0 (the merge conflicts), shows nothing either way: `origin/main` may already have the changes of its commits, or may not. Such a head is not the parent's last commit: keep its commits and let the rebase replay them. If the rebase stops on one of them and settling it leaves nothing to commit, `origin/main` already has that change, so skip the commit with `git rebase --skip`."
        ),
        "{only_merged}"
    );
    // With no merged head to look for there is nothing to say of one.
    assert!(only_stacked.ends_with(" If there is none, rebase as usual."));
    let squash_of_merged = squash_by_hand_note("origin/main", heads.query());
    assert!(
        squash_of_merged.ends_with(
            " shows nothing either way: `origin/main` may already have the changes of its commits, or may not. If there is no parent's last commit and there is such a head, do not squash either: change nothing and report \"Rebase first\" to the user, with the head and the reason. The branch has to be rebased before it can be squashed, and that rebase replays the commits up to the head and stops on the ones that have to be settled."
        ),
        "{squash_of_merged}"
    );
    assert!(!squash_by_hand_note("origin/parent", stacked().query()).contains("Rebase first"));

    let both = StackFlagsInputs {
        stacked: true,
        merged_parents: vec![merged(2, 'a')],
    };
    let squash = squash_by_hand_note("origin/parent", both.query());
    let both = restack_by_hand_note("origin/parent", both.query());
    assert!(both.contains("; or a merged pull request head"), "{both}");

    // The squash's note looks in the same places, and has the agent stop
    // where the rebase's has it restack.
    assert!(squash.starts_with(" This branch may carry commits"));
    assert!(squash.contains("`git merge-base --fork-point origin/parent HEAD`"));
    assert!(
        squash.contains("; or a merged pull request head"),
        "{squash}"
    );
    assert!(squash.contains("do not squash"));
    assert!(squash.contains("report \"Restack first\""));
    assert!(squash.contains("report \"Rebase first\""));
    assert!(!squash.contains("git rebase"));
}
