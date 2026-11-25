//! [`validate_integrated_worktree`] against what an integration turn can
//! leave in the branch's worktree.

use std::path::Path;

use super::tests::{try_git, write, Fixture, State, BRANCH, SESSION};
use super::*;
use crate::git::get_head_sha;

/// The branch's worktree as a turn finds it: a commit landed since the
/// base, an unstaged change to a tracked file, and an untracked file.
/// Returns the fixture, the snapshot and the session's range.
fn started() -> (Fixture, WorktreeSnapshot, String) {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.commit_file(&f.main, "landed.txt", "landed\n", "feat: landed meanwhile");
    write(&f.main, "other.txt", "other, edited\n");
    write(&f.main, "scratch.txt", "scratch\n");
    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    let range = format!("{}..{second}", f.base);
    (f, snapshot, range)
}

fn check(f: &Fixture, snapshot: &WorktreeSnapshot) -> IntegratedWorktree {
    validate_integrated_worktree(&f.main, BRANCH, SESSION, snapshot).unwrap()
}

fn invalid(f: &Fixture, snapshot: &WorktreeSnapshot) -> IntegrationInvalid {
    match check(f, snapshot) {
        IntegratedWorktree::Invalid(why) => why,
        landed => panic!("expected an invalid worktree, got {landed:?}"),
    }
}

fn pick(main: &Path, range: &str) {
    try_git(main, &["cherry-pick", range]).unwrap();
}

fn strings(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| path.to_string()).collect()
}

#[test]
fn commits_picked_onto_the_tip_with_the_rest_untouched_have_landed() {
    let (f, snapshot, range) = started();
    pick(&f.main, &range);
    let before = State::of(&f.main);

    assert_eq!(
        check(&f, &snapshot),
        IntegratedWorktree::Landed {
            head: get_head_sha(&f.main).unwrap()
        }
    );
    // Reading only.
    assert_eq!(State::of(&f.main), before);
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());
}

#[test]
fn a_worktree_that_started_clean_lands_too() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    pick(&f.main, &format!("{}..{second}", f.base));

    assert!(matches!(
        check(&f, &snapshot),
        IntegratedWorktree::Landed { .. }
    ));
}

#[test]
fn a_branch_still_at_the_tip_has_no_commit() {
    let (f, snapshot, _) = started();

    let why = invalid(&f, &snapshot);

    assert_eq!(why, IntegrationInvalid::NoCommit);
    assert_eq!(why.to_string(), "no commit on the branch");
}

#[test]
fn a_pick_stopped_on_a_conflict_is_an_operation_in_progress() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &format!("{}..{second}", f.base)]).unwrap_err();

    assert_eq!(
        invalid(&f, &snapshot),
        IntegrationInvalid::OperationInProgress(GitOperation::CherryPick)
    );
}

#[test]
fn a_worktree_off_the_branch_is_invalid_wherever_its_head_is() {
    let (f, snapshot, range) = started();
    pick(&f.main, &range);

    try_git(&f.main, &["checkout", "-q", "-b", "elsewhere"]).unwrap();
    assert_eq!(
        invalid(&f, &snapshot),
        IntegrationInvalid::NotOnBranch {
            checked_out: Some("elsewhere".to_string())
        }
    );

    try_git(&f.main, &["checkout", "-q", "--detach", BRANCH]).unwrap();
    assert_eq!(
        invalid(&f, &snapshot),
        IntegrationInvalid::NotOnBranch { checked_out: None }
    );
}

#[test]
fn a_branch_moved_off_the_tip_does_not_descend_from_it() {
    let (f, snapshot, _) = started();
    // The uncommitted change would be in a reset's way; a soft one keeps
    // it and still moves the branch below the tip.
    try_git(&f.main, &["reset", "-q", "--soft", &f.base]).unwrap();
    try_git(&f.main, &["commit", "-q", "-m", "rewritten"]).unwrap();
    let head = get_head_sha(&f.main).unwrap();

    assert_eq!(
        invalid(&f, &snapshot),
        IntegrationInvalid::DoesNotDescendFromTip { head }
    );
}

#[test]
fn an_untracked_file_that_appeared_is_named_and_one_that_went_is_not() {
    let (f, snapshot, range) = started();
    pick(&f.main, &range);
    write(&f.main, "left/behind.log", "log\n");

    assert_eq!(
        invalid(&f, &snapshot),
        IntegrationInvalid::NewUntracked(strings(&["left/behind.log"]))
    );

    std::fs::remove_dir_all(f.main.join("left")).unwrap();
    std::fs::remove_file(f.main.join("scratch.txt")).unwrap();
    assert!(matches!(
        check(&f, &snapshot),
        IntegratedWorktree::Landed { .. }
    ));
}

#[test]
fn an_uncommitted_change_that_is_not_as_it_was_is_named() {
    let changed = |damage: &dyn Fn(&Path)| {
        let (f, snapshot, range) = started();
        pick(&f.main, &range);
        damage(&f.main);
        invalid(&f, &snapshot)
    };
    let other = IntegrationInvalid::UncommittedChanged(strings(&["other.txt"]));

    // Edited further.
    assert_eq!(
        changed(&|main| write(main, "other.txt", "other, edited twice\n")),
        other
    );
    // The same content, now in the index.
    assert_eq!(
        changed(&|main| {
            try_git(main, &["add", "other.txt"]).unwrap();
        }),
        other
    );
    // Put back to what is committed.
    assert_eq!(
        changed(&|main| {
            try_git(main, &["checkout", "--", "other.txt"]).unwrap();
        }),
        other
    );
    // Committed along with the session's work.
    assert_eq!(
        changed(&|main| {
            try_git(main, &["commit", "-q", "-am", "swept up"]).unwrap();
        }),
        other
    );
    // A change to a file that had none.
    assert_eq!(
        changed(&|main| write(main, "keep.txt", "keep, edited\n")),
        IntegrationInvalid::UncommittedChanged(strings(&["keep.txt"]))
    );
}

#[test]
fn staged_changes_are_compared_as_the_index_had_them() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    write(&f.main, "keep.txt", "keep, staged\n");
    try_git(&f.main, &["add", "keep.txt"]).unwrap();
    write(&f.main, "keep.txt", "keep, staged, then edited\n");
    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    // A cherry-pick would refuse to start on a dirty index. A turn that
    // commits by other means leaves it as it was.
    try_git(
        &f.main,
        &["commit", "-q", "--allow-empty", "--only", "-m", "landed"],
    )
    .unwrap();
    assert!(matches!(
        check(&f, &snapshot),
        IntegratedWorktree::Landed { .. }
    ));

    // The file reads the same and the index does not.
    try_git(&f.main, &["add", "keep.txt"]).unwrap();
    assert_eq!(
        invalid(&f, &snapshot),
        IntegrationInvalid::UncommittedChanged(strings(&["keep.txt"]))
    );
    let _ = second;
}

#[test]
fn without_a_pinned_snapshot_there_is_nothing_to_check_against() {
    let (f, snapshot, range) = started();
    pick(&f.main, &range);
    discard_integration_snapshot(&f.main, SESSION).unwrap();

    let error = validate_integrated_worktree(&f.main, BRANCH, SESSION, &snapshot).unwrap_err();

    assert!(
        error.to_string().contains("no snapshot is pinned"),
        "{error}"
    );
}

#[test]
fn a_long_list_of_paths_is_counted_past_the_first_ten() {
    let paths: Vec<String> = (0..13).map(|n| format!("file-{n:02}.txt")).collect();

    let message = IntegrationInvalid::NewUntracked(paths).to_string();

    assert!(message.ends_with("file-09.txt and 3 more"), "{message}");
}
