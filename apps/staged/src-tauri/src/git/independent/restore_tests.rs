//! [`restore_worktree_to_snapshot`] against what an integration turn can leave in
//! the branch's worktree, for each state the worktree can have started in.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::restore::restore_with;
use super::tests::{read, try_git, write, Fixture, State, BRANCH, SESSION};
use super::*;
use crate::git::get_head_sha;
use crate::test_utils::run_git_in;

/// Long enough for a test's own unlock, short enough to fail fast.
const LOCK_WAIT: Duration = Duration::from_secs(20);

/// How the branch's worktree was when the integration turn started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    Clean,
    Staged,
    Unstaged,
    Untracked,
    /// All of them at once, with a file that has both staged and unstaged
    /// changes.
    Mixed,
}

impl Start {
    fn has_staged_changes(self) -> bool {
        matches!(self, Start::Staged | Start::Mixed)
    }

    fn set_up(self, main: &Path) {
        let staged = || {
            write(main, "keep.txt", "keep, staged\n");
            write(main, "staged-new.txt", "new and staged\n");
            try_git(main, &["add", "keep.txt", "staged-new.txt"]).unwrap();
            try_git(main, &["rm", "-q", "gone.txt"]).unwrap();
        };
        let unstaged = || {
            write(main, "other.txt", "other, edited\n");
            std::fs::remove_file(main.join("dir/nested.txt")).unwrap();
        };
        let untracked = || {
            write(main, "scratch.txt", "scratch\n");
            write(main, "scratch-dir/deep/notes.txt", "notes\n");
        };
        match self {
            Start::Clean => {}
            Start::Staged => staged(),
            Start::Unstaged => unstaged(),
            Start::Untracked => untracked(),
            Start::Mixed => {
                staged();
                unstaged();
                untracked();
                write(main, "keep.txt", "keep, staged, then edited\n");
                write(main, "staged-new.txt", "new and staged, then edited\n");
            }
        }
    }
}

/// What the turn did to the branch's worktree before it ended badly.
#[derive(Debug, Clone, Copy)]
struct Damage {
    /// A commit of the session's landed on the branch.
    commits_made: bool,
    /// A pick stopped on a conflict and was left there.
    stopped_mid_cherry_pick: bool,
    /// Tracked files were changed and left uncommitted, the ones that were
    /// already changed among them.
    extra_uncommitted_changes: bool,
    /// Files appeared that git does not track.
    new_untracked_files: bool,
}

impl Damage {
    /// Every combination of the four, from none of them to all.
    fn all() -> Vec<Damage> {
        (0..16)
            .map(|bits| Damage {
                commits_made: bits & 1 != 0,
                stopped_mid_cherry_pick: bits & 2 != 0,
                extra_uncommitted_changes: bits & 4 != 0,
                new_untracked_files: bits & 8 != 0,
            })
            .collect()
    }

    /// Do it, as an agent would have. `first` is the session's commit that
    /// applies cleanly, `second` the one that conflicts with the branch.
    fn inflict(self, start: Start, f: &Fixture, first: &str, second: &str) {
        let main = f.main.as_path();
        if (self.commits_made || self.stopped_mid_cherry_pick) && start.has_staged_changes() {
            // Git picks nothing while anything is staged, so an agent set
            // on picking unstages what was there first.
            try_git(main, &["reset", "-q"]).unwrap();
        }
        match (self.commits_made, self.stopped_mid_cherry_pick) {
            (true, true) => {
                let range = format!("{}..{second}", f.base);
                try_git(main, &["cherry-pick", &range]).expect_err("the pick did not stop");
                assert_eq!(read(main, "feature.txt"), "feature\n");
            }
            (true, false) => {
                try_git(main, &["cherry-pick", first]).unwrap();
            }
            (false, true) => {
                try_git(main, &["cherry-pick", second]).expect_err("the pick did not stop");
            }
            (false, false) => {}
        }
        if self.stopped_mid_cherry_pick {
            assert_eq!(
                operation_in_progress(main).unwrap(),
                Some(GitOperation::CherryPick)
            );
        }
        if self.extra_uncommitted_changes {
            write(main, "dir/extra.rs", "left staged\n");
            try_git(main, &["add", "dir/extra.rs"]).unwrap();
            write(main, "shared.txt", "one\nhalf resolved\nthree\n");
            if self.stopped_mid_cherry_pick {
                // A conflict resolved, staged, and edited again: the state
                // git will not abort a pick over.
                try_git(main, &["add", "shared.txt"]).unwrap();
                write(main, "shared.txt", "one\nresolved again\nthree\n");
            }
            // What was already changed, changed again.
            write(main, "keep.txt", "keep, overwritten by the turn\n");
            write(main, "other.txt", "other, overwritten by the turn\n");
            if main.join("staged-new.txt").exists() {
                try_git(
                    main,
                    &[
                        "rm",
                        "-qf",
                        "--cached",
                        "--ignore-unmatch",
                        "staged-new.txt",
                    ],
                )
                .unwrap();
                write(main, "staged-new.txt", "overwritten by the turn\n");
            }
        }
        if self.new_untracked_files {
            write(main, "turn-output.log", "log\n");
            write(main, "turn-dir/deep/file.txt", "file\n");
            // Inside a directory that was there, beside what it had.
            write(main, "dir/turn-file.txt", "file\n");
        }
    }
}

/// Every combination of damage against one starting state. The worktree is
/// used for all of them in turn, which only works if each restore really
/// does put everything back.
fn restores_every_damage_from(start: Start) {
    let f = Fixture::new();
    let (first, second) = f.implement();
    let tip = f.land_a_conflicting_commit();
    start.set_up(&f.main);
    let started = State::of(&f.main);

    for damage in Damage::all() {
        let case = format!("{start:?}, {damage:?}");
        let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
        assert_eq!(snapshot.tip, tip, "{case}");
        assert_eq!(State::of(&f.main), started, "the snapshot: {case}");

        damage.inflict(start, &f, &first, &second);
        let head_before = get_head_sha(&f.main).unwrap();

        let outcome = restore_with(
            &f.main,
            BRANCH,
            SESSION,
            Some(&snapshot.untracked_paths),
            LOCK_WAIT,
        )
        .unwrap_or_else(|e| panic!("{case}: {e}"));

        let RestoreOutcome::Restored {
            tip: restored_to,
            aborted,
            head_before: reported_head,
            removed_untracked,
        } = outcome
        else {
            panic!("{case}: {outcome:?}");
        };
        assert_eq!(restored_to, tip, "{case}");
        assert_eq!(
            aborted,
            damage
                .stopped_mid_cherry_pick
                .then_some(GitOperation::CherryPick),
            "{case}"
        );
        assert_eq!(reported_head, head_before, "{case}");
        assert_eq!(
            reported_head != tip,
            damage.commits_made,
            "the commits the reset took off the branch: {case}"
        );
        if damage.new_untracked_files {
            for path in [
                "turn-output.log",
                "turn-dir/deep/file.txt",
                "dir/turn-file.txt",
            ] {
                assert!(
                    removed_untracked.iter().any(|p| p == path),
                    "{path}: {case}"
                );
            }
        }
        // HEAD at the tip on the branch, the same status, the same index,
        // the same files with the same content, nothing in progress.
        assert_eq!(State::of(&f.main), started, "{case}");
        assert_eq!(
            pinned_integration_snapshot(&f.main, SESSION).unwrap(),
            None,
            "{case}"
        );

        // Run again, it finds nothing owed and touches nothing.
        let again = restore_with(
            &f.main,
            BRANCH,
            SESSION,
            Some(&snapshot.untracked_paths),
            LOCK_WAIT,
        )
        .unwrap();
        assert_eq!(again, RestoreOutcome::NothingPinned, "{case}");
        assert_eq!(State::of(&f.main), started, "restored twice: {case}");
    }
    // The stash list was never used, and the side worktree never touched.
    assert_eq!(f.clone.run_git(&["stash", "list"]), "");
    assert_eq!(get_head_sha(&f.side).unwrap(), second);
    assert!(list_uncommitted_paths(&f.side).unwrap().is_empty());
}

#[test]
fn restores_a_worktree_that_started_clean() {
    restores_every_damage_from(Start::Clean);
}

#[test]
fn restores_a_worktree_that_started_with_staged_changes() {
    restores_every_damage_from(Start::Staged);
}

#[test]
fn restores_a_worktree_that_started_with_unstaged_changes() {
    restores_every_damage_from(Start::Unstaged);
}

#[test]
fn restores_a_worktree_that_started_with_untracked_files() {
    restores_every_damage_from(Start::Untracked);
}

#[test]
fn restores_a_worktree_that_started_with_all_of_them() {
    restores_every_damage_from(Start::Mixed);
}

/// An agent's `git add -A` sweeps up the files that were untracked before
/// it started. The reset must not take them off the disk along with the
/// commit, or the index entry, they ended up in.
#[test]
fn untracked_files_the_turn_staged_or_committed_are_still_there_afterwards() {
    for stopped_mid_cherry_pick in [false, true] {
        let f = Fixture::new();
        let (first, second) = f.implement();
        f.land_a_conflicting_commit();
        Start::Untracked.set_up(&f.main);
        write(&f.main, "odd [name]*.txt", "odd\n");
        let started = State::of(&f.main);
        let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();

        // One of them is committed with the session's change, the others
        // left staged, beside a file of the turn's own.
        try_git(&f.main, &["cherry-pick", &first]).unwrap();
        try_git(&f.main, &["add", "scratch.txt"]).unwrap();
        try_git(&f.main, &["commit", "-q", "--amend", "--no-edit"]).unwrap();
        if stopped_mid_cherry_pick {
            try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
        }
        write(&f.main, "turn-output.log", "log\n");
        try_git(&f.main, &["add", "-A"]).unwrap();
        assert!(list_uncommitted_paths(&f.main)
            .unwrap()
            .untracked
            .is_empty());

        let outcome = restore_with(
            &f.main,
            BRANCH,
            SESSION,
            Some(&snapshot.untracked_paths),
            LOCK_WAIT,
        )
        .unwrap();

        assert!(
            matches!(outcome, RestoreOutcome::Restored { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            State::of(&f.main),
            started,
            "stopped mid cherry-pick: {stopped_mid_cherry_pick}"
        );
    }
}

/// A second restore must not take the first for unfinished: by then the
/// worktree is the user's again, and what they did since stays.
#[test]
fn a_restore_run_twice_leaves_alone_what_was_done_in_between() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    Start::Mixed.set_up(&f.main);
    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["reset", "-q"]).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    let restore = || {
        restore_with(
            &f.main,
            BRANCH,
            SESSION,
            Some(&snapshot.untracked_paths),
            LOCK_WAIT,
        )
        .unwrap()
    };
    assert!(matches!(restore(), RestoreOutcome::Restored { .. }));

    // The user carries on: an edit, a new file, a commit of their own.
    write(&f.main, "other.txt", "other, edited after the restore\n");
    write(&f.main, "written-later.txt", "later\n");
    let later = f.commit_file(&f.main, "later.txt", "later\n", "feat: after the restore");
    let carried_on = State::of(&f.main);

    assert_eq!(restore(), RestoreOutcome::NothingPinned);
    assert_eq!(State::of(&f.main), carried_on);
    assert_eq!(get_head_sha(&f.main).unwrap(), later);
}

/// A reset to origin or a discard runs outside the queue. One that lands
/// during the turn leaves the branch where the user put it.
#[test]
fn a_branch_reset_underneath_is_left_where_it_was_put() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    write(&f.main, "scratch.txt", "scratch\n");
    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    let pinned = pinned_integration_snapshot(&f.main, SESSION).unwrap();

    // The user resets the branch to before the tip, and the agent, none
    // the wiser, leaves a pick stopped on top of that.
    try_git(&f.main, &["reset", "-q", "--hard", &f.base]).unwrap();
    write(
        &f.main,
        "shared.txt",
        "one\ntwo, edited after the reset\nthree\n",
    );
    try_git(&f.main, &["commit", "-qam", "fix: on the reset branch"]).unwrap();
    let put = get_head_sha(&f.main).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    write(&f.main, "turn-output.log", "log\n");

    let outcome = restore_with(
        &f.main,
        BRANCH,
        SESSION,
        Some(&snapshot.untracked_paths),
        LOCK_WAIT,
    )
    .unwrap();

    assert_eq!(
        outcome,
        RestoreOutcome::HeadLeftAlone {
            tip: tip.clone(),
            aborted: Some(GitOperation::CherryPick),
            head: put.clone(),
            why: HeadLeftAlone::DoesNotDescendFromTip,
        }
    );
    // The pick was ended, and that is all: no reset, nothing re-applied,
    // nothing removed.
    assert_eq!(operation_in_progress(&f.main).unwrap(), None);
    assert_eq!(get_head_sha(&f.main).unwrap(), put);
    assert_eq!(
        run_git_in(&f.main, &["rev-parse", "--abbrev-ref", "HEAD"]),
        BRANCH
    );
    assert_eq!(
        read(&f.main, "keep.txt"),
        "keep\n",
        "as the user's reset left it"
    );
    assert_eq!(read(&f.main, "turn-output.log"), "log\n");
    assert_eq!(read(&f.main, "scratch.txt"), "scratch\n");
    // The changes the reset discarded are still held, for whoever looks.
    assert_eq!(
        pinned_integration_snapshot(&f.main, SESSION).unwrap(),
        pinned
    );

    // Asked again, the answer is the same and nothing more is done.
    let before = State::of(&f.main);
    let again = restore_with(&f.main, BRANCH, SESSION, None, LOCK_WAIT).unwrap();
    assert_eq!(
        again,
        RestoreOutcome::HeadLeftAlone {
            tip,
            aborted: None,
            head: put,
            why: HeadLeftAlone::DoesNotDescendFromTip,
        }
    );
    assert_eq!(State::of(&f.main), before);
}

/// A reset on a detached `HEAD`, or on another branch, would move the wrong
/// thing and call the branch restored.
#[test]
fn a_worktree_no_longer_on_the_branch_is_not_reset() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    let tip = f.land_a_conflicting_commit();
    let restore = || restore_with(&f.main, BRANCH, SESSION, Some(&[]), LOCK_WAIT).unwrap();

    // Detached, on commits that descend from the tip.
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["checkout", "-q", "--detach"]).unwrap();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    let detached_at = get_head_sha(&f.main).unwrap();
    assert_eq!(
        restore(),
        RestoreOutcome::HeadLeftAlone {
            tip: tip.clone(),
            aborted: None,
            head: detached_at.clone(),
            why: HeadLeftAlone::NotOnBranch { checked_out: None },
        }
    );
    assert_eq!(get_head_sha(&f.main).unwrap(), detached_at);
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());

    // On another branch.
    try_git(&f.main, &["checkout", "-q", "-b", "elsewhere"]).unwrap();
    assert_eq!(
        restore(),
        RestoreOutcome::HeadLeftAlone {
            tip: tip.clone(),
            aborted: None,
            head: detached_at.clone(),
            why: HeadLeftAlone::NotOnBranch {
                checked_out: Some("elsewhere".to_string()),
            },
        }
    );
    assert_eq!(get_head_sha(&f.main).unwrap(), detached_at);

    // Back on the branch, which never moved, the restore goes through.
    try_git(&f.main, &["checkout", "-q", BRANCH]).unwrap();
    assert!(matches!(restore(), RestoreOutcome::Restored { .. }));
    assert_eq!(get_head_sha(&f.main).unwrap(), tip);
}

/// A rebase detaches `HEAD` while it runs. Its abort puts the branch back,
/// and the reset then takes off whatever it had already rewritten.
#[test]
fn a_rebase_left_in_progress_is_aborted_back_onto_the_branch() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    let started = State::of(&f.main);
    let snapshot = snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["stash", "-q"]).unwrap();
    try_git(&f.main, &["rebase", &second]).expect_err("the rebase did not stop");
    assert_eq!(
        run_git_in(&f.main, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD"
    );

    let outcome = restore_with(
        &f.main,
        BRANCH,
        SESSION,
        Some(&snapshot.untracked_paths),
        LOCK_WAIT,
    )
    .unwrap();

    assert!(
        matches!(
            outcome,
            RestoreOutcome::Restored {
                aborted: Some(GitOperation::Rebase),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
    // What the agent stashed is its own mess, left in the stash list.
    try_git(&f.main, &["stash", "drop", "-q"]).unwrap();
}

/// After a crash the list of untracked files that were there is gone, so
/// none is removed: one of them might be the user's.
#[test]
fn without_the_list_of_untracked_files_none_is_removed() {
    let f = Fixture::new();
    let (first, second) = f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, staged\n");
    try_git(&f.main, &["add", "keep.txt"]).unwrap();
    write(&f.main, "other.txt", "other, edited\n");
    write(&f.main, "scratch.txt", "scratch\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["reset", "-q"]).unwrap();
    let range = format!("{}..{second}", f.base);
    try_git(&f.main, &["cherry-pick", &range]).expect_err("the pick did not stop");
    write(&f.main, "turn-output.log", "log\n");

    // All a restart has: the session's refs.
    let outcome = restore_with(&f.main, BRANCH, SESSION, None, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        tip: restored_to,
        aborted,
        head_before,
        removed_untracked,
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(restored_to, tip);
    assert_eq!(aborted, Some(GitOperation::CherryPick));
    assert_ne!(head_before, tip, "the pick of {first} had landed");
    assert_eq!(removed_untracked, [""; 0]);
    assert_eq!(read(&f.main, "turn-output.log"), "log\n");
    std::fs::remove_file(f.main.join("turn-output.log")).unwrap();
    assert_eq!(State::of(&f.main), started, "everything else is back");
}

/// The tip is the snapshot's own, read from its ref: a restore after a
/// restart goes back to where the snapshot was taken whatever else was
/// recorded, or not, before the crash.
#[test]
fn restores_to_the_tip_the_snapshot_was_taken_at() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    let tip = f.land_a_conflicting_commit();
    for dirty in [false, true] {
        if dirty {
            write(&f.main, "keep.txt", "keep, edited\n");
        }
        let started = State::of(&f.main);
        snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
        if dirty {
            try_git(&f.main, &["checkout", "--", "keep.txt"]).unwrap();
        }
        try_git(&f.main, &["cherry-pick", &first]).unwrap();
        write(&f.main, "other.txt", "left by the turn\n");

        let outcome = restore_with(&f.main, BRANCH, SESSION, None, LOCK_WAIT).unwrap();

        assert!(
            matches!(&outcome, RestoreOutcome::Restored { tip: to, .. } if *to == tip),
            "{outcome:?}"
        );
        assert_eq!(State::of(&f.main), started);
    }
}

fn index_lock_of(worktree: &Path) -> PathBuf {
    PathBuf::from(run_git_in(worktree, &["rev-parse", "--absolute-git-dir"])).join("index.lock")
}

/// A command the killed agent started can hold the index for a moment
/// longer than the agent lived.
#[test]
fn waits_for_an_index_lock_that_is_let_go_of() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    let lock = index_lock_of(&f.main);
    std::fs::write(&lock, "").unwrap();

    let outcome = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(400));
            std::fs::remove_file(&lock).unwrap();
        });
        restore_with(&f.main, BRANCH, SESSION, Some(&[]), LOCK_WAIT)
    })
    .unwrap();

    assert!(
        matches!(outcome, RestoreOutcome::Restored { .. }),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
}

/// The wait is bounded. A lock that stays fails the restore with the
/// snapshot still pinned, and the restore goes through once it is gone.
#[test]
fn a_lock_that_stays_fails_the_restore_which_can_be_run_again() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    let lock = index_lock_of(&f.main);
    std::fs::write(&lock, "").unwrap();

    let failed = restore_with(
        &f.main,
        BRANCH,
        SESSION,
        Some(&[]),
        Duration::from_millis(300),
    )
    .unwrap_err();

    assert!(failed.to_string().contains("index.lock"), "{failed}");
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());

    std::fs::remove_file(&lock).unwrap();
    let outcome = restore_with(&f.main, BRANCH, SESSION, Some(&[]), LOCK_WAIT).unwrap();
    assert!(
        matches!(outcome, RestoreOutcome::Restored { .. }),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
}
