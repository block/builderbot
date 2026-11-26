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

        let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT)
            .unwrap_or_else(|e| panic!("{case}: {e}"));

        let RestoreOutcome::Restored {
            tip: restored_to,
            aborted,
            head_before: reported_head,
            removed_untracked,
            set_aside,
        } = outcome
        else {
            panic!("{case}: {outcome:?}");
        };
        assert_eq!(set_aside, None, "a restore that held the worktree: {case}");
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
        let again = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();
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
        snapshot_uncommitted_changes(&f.main, SESSION).unwrap();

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

        let outcome =
            restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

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
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["reset", "-q"]).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    let restore =
        || restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();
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
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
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

    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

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
    // The changes the reset discarded are still held, for whoever looks,
    // with where the branch was when the restore gave up.
    assert_eq!(
        pinned_integration_snapshot(&f.main, SESSION).unwrap(),
        pinned.map(|pinned| PinnedSnapshot {
            left_at: Some(put.clone()),
            ..pinned
        })
    );

    // Asked again, the answer is the same and nothing more is done.
    let before = State::of(&f.main);
    let again = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();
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
    let restore =
        || restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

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
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["stash", "-q"]).unwrap();
    try_git(&f.main, &["rebase", &second]).expect_err("the rebase did not stop");
    assert_eq!(
        run_git_in(&f.main, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD"
    );

    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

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

/// A snapshot that has lost its list of the untracked files that were
/// there cannot tell the turn's from the user's, so none is removed.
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
    let list = format!(
        "{}untracked",
        integration_snapshot_namespace(SESSION).unwrap()
    );
    try_git(&f.main, &["update-ref", "-d", &list]).unwrap();

    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        tip: restored_to,
        aborted,
        head_before,
        removed_untracked,
        set_aside: None,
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

        let outcome =
            restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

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
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT)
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
        SinceSnapshot::Held,
        Duration::from_millis(300),
    )
    .unwrap_err();

    assert!(failed.to_string().contains("index.lock"), "{failed}");
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());

    std::fs::remove_file(&lock).unwrap();
    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();
    assert!(
        matches!(outcome, RestoreOutcome::Restored { .. }),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
}

// ---------------------------------------------------------------------------
// From the snapshot's refs alone, and after the worktree was given up
// ---------------------------------------------------------------------------

/// What a restore after a crash has is the session's refs. They hold the
/// list of the files that were untracked, so the file the user had there,
/// which the agent staged, is kept, and the file the turn made is removed.
#[test]
fn a_restore_from_the_refs_alone_tells_the_users_untracked_files_from_the_turns() {
    let f = Fixture::new();
    let (first, second) = f.implement();
    f.land_a_conflicting_commit();
    write(&f.main, "notes.txt", "the user's notes\n");
    write(&f.main, "drafts/idea.txt", "an idea\n");
    let started = State::of(&f.main);
    // Nothing of this call is kept: the next one reads the clone.
    drop(snapshot_uncommitted_changes(&f.main, SESSION).unwrap());

    // The agent commits one of the user's files with a pick, stages the
    // other, and stops in a conflict beside a file of its own.
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    try_git(&f.main, &["add", "notes.txt"]).unwrap();
    try_git(&f.main, &["commit", "-q", "--amend", "--no-edit"]).unwrap();
    try_git(&f.main, &["add", "drafts/idea.txt"]).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    write(&f.main, "made-by-the-turn.txt", "the turn's\n");

    let outcome =
        restore_worktree_to_snapshot(&f.main, BRANCH, SESSION, SinceSnapshot::Held).unwrap();

    let RestoreOutcome::Restored {
        removed_untracked, ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(removed_untracked, ["made-by-the-turn.txt"]);
    assert_eq!(read(&f.main, "notes.txt"), "the user's notes\n");
    assert_eq!(read(&f.main, "drafts/idea.txt"), "an idea\n");
    assert_eq!(State::of(&f.main), started);
}

/// The snapshot of a worktree with no untracked files pins an empty list,
/// which is not the same as no list: everything untracked is the turn's.
#[test]
fn an_empty_list_of_untracked_files_is_still_a_list() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    f.land_a_conflicting_commit();
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    assert_eq!(
        pinned_integration_snapshot(&f.main, SESSION)
            .unwrap()
            .unwrap()
            .untracked,
        Some(Vec::new())
    );
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    write(&f.main, "made-by-the-turn.txt", "the turn's\n");

    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

    assert!(
        matches!(outcome, RestoreOutcome::Restored { .. }),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
}

/// The case the ancestry rule cannot tell apart from the turn's own
/// commits: the attempt ended with its snapshot still pinned, the worktree
/// was given up, and other sessions landed on the branch since. `HEAD`
/// descends from the snapshot's tip, and every commit past it is someone
/// else's. A restore that did not hold the worktree throughout touches
/// nothing.
#[test]
fn a_branch_others_landed_on_since_the_attempt_is_not_reset() {
    let f = Fixture::new();
    f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();

    // The attempt is over and the branch's queue went on: two commits
    // land, and the user has work of their own in the worktree again.
    try_git(&f.main, &["checkout", "--", "keep.txt"]).unwrap();
    f.commit_file(&f.main, "landed-1.txt", "one\n", "feat: landed since, 1");
    let landed = f.commit_file(&f.main, "landed-2.txt", "two\n", "feat: landed since, 2");
    write(&f.main, "other.txt", "other, edited since\n");
    write(&f.main, "scratch.txt", "scratch\n");
    let before = State::of(&f.main);

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    assert_eq!(
        outcome,
        RestoreOutcome::HeadLeftAlone {
            tip: tip.clone(),
            aborted: None,
            head: landed.clone(),
            why: HeadLeftAlone::MovedSinceAttempt { last_seen_at: tip },
        }
    );
    assert_eq!(get_head_sha(&f.main).unwrap(), landed);
    assert_eq!(State::of(&f.main), before, "nothing was touched");
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());
}

/// A branch that is still at the snapshot's tip has had nothing land on it,
/// so a restore that gave the worktree up in between still puts it back.
#[test]
fn a_branch_still_at_the_tip_is_restored_after_the_worktree_was_given_up() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["checkout", "--", "keep.txt"]).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    assert!(
        matches!(
            outcome,
            RestoreOutcome::Restored {
                aborted: Some(GitOperation::CherryPick),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
}

/// A turn that committed leaves the branch past the tip. The restore that
/// could not be done then records where it left the branch, which is what
/// lets a later one tell the turn's commits from commits landed since.
#[test]
fn a_restore_that_gave_up_records_where_it_left_the_branch() {
    let f = Fixture::new();
    let (first, second) = f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["checkout", "--", "keep.txt"]).unwrap();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    let left_at = get_head_sha(&f.main).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");

    // The run's own restore finds the index locked and gives up.
    let lock = index_lock_of(&f.main);
    std::fs::write(&lock, "").unwrap();
    restore_with(
        &f.main,
        BRANCH,
        SESSION,
        SinceSnapshot::Held,
        Duration::from_millis(300),
    )
    .unwrap_err();
    std::fs::remove_file(&lock).unwrap();
    let pinned = pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .unwrap();
    assert_eq!(pinned.tip, tip);
    assert_eq!(pinned.left_at.as_deref(), Some(left_at.as_str()));

    // Nothing has landed since: the retry's restore takes the turn's
    // commit off the branch.
    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();
    assert!(
        matches!(&outcome, RestoreOutcome::Restored { head_before, .. } if *head_before == left_at),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
}

/// The same, with a commit landed on top of where the restore left the
/// branch: the turn's commit is under someone else's now, and stays.
#[test]
fn a_branch_that_moved_on_from_where_a_restore_left_it_is_not_reset() {
    let f = Fixture::new();
    let (first, second) = f.implement();
    let tip = f.land_a_conflicting_commit();
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    let left_at = get_head_sha(&f.main).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    let lock = index_lock_of(&f.main);
    std::fs::write(&lock, "").unwrap();
    restore_with(
        &f.main,
        BRANCH,
        SESSION,
        SinceSnapshot::Held,
        Duration::from_millis(300),
    )
    .unwrap_err();
    std::fs::remove_file(&lock).unwrap();

    // Someone ends the pick by hand and the queue goes on.
    try_git(&f.main, &["cherry-pick", "--abort"]).unwrap();
    let landed = f.commit_file(&f.main, "landed.txt", "landed\n", "feat: landed since");
    let before = State::of(&f.main);

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    assert_eq!(
        outcome,
        RestoreOutcome::HeadLeftAlone {
            tip,
            aborted: None,
            head: landed,
            why: HeadLeftAlone::MovedSinceAttempt {
                last_seen_at: left_at
            },
        }
    );
    assert_eq!(State::of(&f.main), before);
}

/// A new snapshot is a new attempt: what an earlier one recorded about
/// where it left the branch does not carry over, even where the earlier
/// snapshot was only half deleted (its tip goes first).
#[test]
fn a_new_snapshot_forgets_where_an_earlier_restore_left_the_branch() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    f.land_a_conflicting_commit();
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    record_left_at_by_a_failed_restore(&f);
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .unwrap()
        .left_at
        .is_some());
    let namespace = integration_snapshot_namespace(SESSION).unwrap();
    try_git(&f.main, &["update-ref", "-d", &format!("{namespace}tip")]).unwrap();
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);

    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();

    let pinned = pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .unwrap();
    assert_eq!(pinned.left_at, None);
    assert_eq!(pinned.tip, get_head_sha(&f.main).unwrap());
}

/// Dropping a snapshot takes all of its refs, and the list of the pinned
/// ones no longer names the session.
#[test]
fn a_discarded_snapshot_leaves_no_ref_behind() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    write(&f.main, "keep.txt", "keep, edited\n");
    write(&f.main, "scratch.txt", "scratch\n");
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    record_left_at_by_a_failed_restore(&f);
    assert_eq!(
        list_pinned_integration_snapshots(f.clone.path()).unwrap(),
        [SESSION]
    );

    discard_integration_snapshot(&f.main, SESSION).unwrap();

    assert_eq!(
        try_git(
            &f.main,
            &["for-each-ref", "--format=%(refname)", "refs/staged/"]
        )
        .unwrap(),
        ""
    );
    assert!(list_pinned_integration_snapshots(f.clone.path())
        .unwrap()
        .is_empty());
}

/// Have a restore fail on a locked index, so that it records where it
/// left the branch.
fn record_left_at_by_a_failed_restore(f: &Fixture) {
    let lock = index_lock_of(&f.main);
    std::fs::write(&lock, "").unwrap();
    restore_with(
        &f.main,
        BRANCH,
        SESSION,
        SinceSnapshot::Held,
        Duration::from_millis(300),
    )
    .unwrap_err();
    std::fs::remove_file(&lock).unwrap();
}

/// The refs kept for [`SESSION`] outside its snapshot, by name.
fn kept_refs(f: &Fixture) -> Vec<String> {
    let namespace = kept_changes_namespace(SESSION).unwrap();
    try_git(
        &f.main,
        &["for-each-ref", "--format=%(refname)", &namespace],
    )
    .unwrap()
    .lines()
    .map(str::to_string)
    .collect()
}

/// A's restore could not be done, so its snapshot stays pinned and the
/// branch stays where its turn left it. A's row ended all the same, and the
/// branch's next session, B, was started in the worktree and stopped with
/// its work half done: an edit to a tracked file and a new file. Then A is
/// retried. The branch has not moved, so the retry's restore resets it,
/// and B's work is not A's to throw away: the edit is kept in a commit and
/// the new file stays where it is.
#[test]
fn work_left_in_the_worktree_after_the_attempt_survives_the_retrys_restore() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    let left_at = get_head_sha(&f.main).unwrap();
    record_left_at_by_a_failed_restore(&f);

    // B, in the worktree A gave up.
    write(
        &f.main,
        "other.txt",
        "other, half done by the next session\n",
    );
    write(
        &f.main,
        "next-session/new.txt",
        "new, and not committed yet\n",
    );

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        tip: restored_to,
        head_before,
        removed_untracked,
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(restored_to, tip);
    assert_eq!(head_before, left_at);
    assert_eq!(removed_untracked, [""; 0], "no untracked file is removed");
    assert_eq!(set_aside.paths, ["keep.txt", "other.txt"]);

    // The edit is in the commit, under a ref that outlasts the snapshot.
    let kept = &set_aside.kept;
    assert_eq!(kept_refs(&f), [kept.reference.clone()]);
    assert_eq!(
        try_git(&f.main, &["rev-parse", &kept.reference])
            .unwrap()
            .trim(),
        kept.commit
    );
    assert_eq!(
        try_git(&f.main, &["show", &format!("{}:other.txt", kept.commit)]).unwrap(),
        "other, half done by the next session\n"
    );
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);
    // The new file is where it was.
    assert_eq!(
        read(&f.main, "next-session/new.txt"),
        "new, and not committed yet\n"
    );

    // Everything else is as A's turn found it.
    assert_eq!(read(&f.main, "other.txt"), "other\n");
    std::fs::remove_dir_all(f.main.join("next-session")).unwrap();
    assert_eq!(State::of(&f.main), started);

    // And the commit gives the edit back.
    try_git(&f.main, &["checkout", &kept.commit, "--", "other.txt"]).unwrap();
    assert_eq!(
        read(&f.main, "other.txt"),
        "other, half done by the next session\n"
    );
}

/// The same for someone who followed the row's text: the earlier restore
/// reset the worktree and could not re-apply the snapshot, so they applied
/// it by hand and went on editing. The retry's restore re-applies the
/// snapshot as it was, and what they did since is in the commit it set
/// aside, on its own, where `git stash apply` brings it back.
#[test]
fn edits_made_on_top_of_a_snapshot_applied_by_hand_are_set_aside() {
    let f = Fixture::new();
    f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    let changes = pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .unwrap()
        .changes
        .unwrap();
    // What a restore that got as far as its reset leaves.
    try_git(&f.main, &["reset", "-q", "--hard", &tip]).unwrap();
    try_git(&f.main, &["stash", "apply", "-q", &changes]).unwrap();
    write(&f.main, "keep.txt", "keep, edited, and edited again\n");

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(State::of(&f.main), started);
    try_git(&f.main, &["checkout", "--", "keep.txt"]).unwrap();
    try_git(&f.main, &["stash", "apply", "-q", &set_aside.kept.commit]).unwrap();
    assert_eq!(
        read(&f.main, "keep.txt"),
        "keep, edited, and edited again\n"
    );
}

/// A worktree that still holds exactly what the snapshot does has nothing
/// to set aside: the restore puts those very changes back.
#[test]
fn the_snapshots_own_changes_are_not_set_aside() {
    let f = Fixture::new();
    f.implement();
    f.land_a_conflicting_commit();
    Start::Mixed.set_up(&f.main);
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    record_left_at_by_a_failed_restore(&f);

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    assert!(
        matches!(
            outcome,
            RestoreOutcome::Restored {
                set_aside: None,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
    assert_eq!(kept_refs(&f), [""; 0]);
}

/// An untracked file that has appeared where the snapshot adds one would
/// stop the re-apply half way, after the reset. A restore that held the
/// worktree removes it, as the turn's. One that did not cannot tell whose
/// it is: it refuses before it resets anything, and the file stays.
#[test]
fn an_untracked_file_in_the_way_of_the_re_apply_refuses_a_released_restore() {
    let f = Fixture::new();
    f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "staged-new.txt", "new and staged\n");
    try_git(&f.main, &["add", "staged-new.txt"]).unwrap();
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    // A restore that reset and then could not re-apply; and since then a
    // file of the same name, with something else in it, and an edit.
    try_git(&f.main, &["reset", "-q", "--hard", &tip]).unwrap();
    write(
        &f.main,
        "staged-new.txt",
        "someone else's file of that name\n",
    );
    write(&f.main, "other.txt", "other, edited since\n");
    let before = State::of(&f.main);

    let error = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT)
        .unwrap_err()
        .to_string();

    assert!(error.contains("staged-new.txt"), "{error}");
    assert_eq!(State::of(&f.main), before, "nothing was touched");
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());
    assert_eq!(kept_refs(&f), [""; 0]);

    // Out of the way, the restore goes through and sets the edit aside.
    std::fs::remove_file(f.main.join("staged-new.txt")).unwrap();
    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();
    assert!(
        matches!(
            &outcome,
            RestoreOutcome::Restored { set_aside: Some(set_aside), .. }
                if set_aside.paths == ["other.txt"]
        ),
        "{outcome:?}"
    );
    assert_eq!(read(&f.main, "staged-new.txt"), "new and staged\n");
}

/// An untracked file where the tip has a tracked one is written over by
/// the reset itself. That takes an index with the file taken out of it,
/// which `git rm --cached` leaves.
#[test]
fn an_untracked_file_the_reset_would_write_over_refuses_a_released_restore() {
    let f = Fixture::new();
    f.implement();
    f.land_a_conflicting_commit();
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    record_left_at_by_a_failed_restore(&f);
    try_git(&f.main, &["rm", "-q", "--cached", "keep.txt"]).unwrap();
    try_git(
        &f.main,
        &["commit", "-q", "-m", "chore: stop tracking keep.txt"],
    )
    .unwrap();
    try_git(&f.main, &["reset", "-q", "--soft", "HEAD^"]).unwrap();
    write(&f.main, "keep.txt", "kept out of git, and edited\n");
    assert_eq!(
        list_uncommitted_paths(&f.main).unwrap().untracked,
        ["keep.txt"]
    );

    let error = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT)
        .unwrap_err()
        .to_string();

    assert!(error.contains("keep.txt"), "{error}");
    assert_eq!(read(&f.main, "keep.txt"), "kept out of git, and edited\n");
}

/// Unmerged files cannot be committed, so they cannot be set aside. With
/// no operation in progress to abort, they are someone's merge by hand.
#[test]
fn unmerged_files_with_nothing_in_progress_refuse_a_released_restore() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    record_left_at_by_a_failed_restore(&f);
    // `-n` applies the change and records no pick to go back to.
    try_git(&f.main, &["cherry-pick", "-n", &second]).expect_err("the pick did not conflict");
    assert_eq!(operation_in_progress(&f.main).unwrap(), None);
    let before = State::of(&f.main);

    let error = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT)
        .unwrap_err()
        .to_string();

    assert!(error.contains("shared.txt"), "{error}");
    assert_eq!(State::of(&f.main), before, "nothing was touched");
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());
}

/// A restore nobody asked for has no one to tell what it set aside. Where
/// there is something, it resets nothing and leaves the snapshot pinned
/// for a restore that can say.
#[test]
fn an_unattended_restore_leaves_work_in_the_worktree_where_it_is() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    f.land_a_conflicting_commit();
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    record_left_at_by_a_failed_restore(&f);
    write(
        &f.main,
        "other.txt",
        "other, edited while Staged was closed\n",
    );
    let before = State::of(&f.main);

    let unattended = || {
        restore_with(
            &f.main,
            BRANCH,
            SESSION,
            SinceSnapshot::ReleasedUnattended,
            LOCK_WAIT,
        )
        .unwrap()
    };
    let outcome = unattended();

    assert!(
        matches!(
            &outcome,
            RestoreOutcome::HeadLeftAlone {
                why: HeadLeftAlone::UncommittedWorkSince { paths },
                ..
            } if paths == &["other.txt"]
        ),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), before, "nothing was touched");
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());
    assert_eq!(kept_refs(&f), [""; 0]);

    // With nothing to set aside it restores like any other.
    try_git(&f.main, &["checkout", "--", "other.txt"]).unwrap();
    let outcome = unattended();
    assert!(
        matches!(
            outcome,
            RestoreOutcome::Restored {
                set_aside: None,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
}

/// A snapshot that is dropped without having been put back takes the only
/// name of the commit that holds the worktree's uncommitted changes with
/// it. The commit is kept under a ref outside the snapshot's, which
/// nothing that drops a snapshot reaches.
#[test]
fn a_dropped_snapshots_changes_are_kept_under_a_ref_of_their_own() {
    let f = Fixture::new();
    f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    let changes = pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .unwrap()
        .changes
        .unwrap();
    // The changes are nowhere else: a restore reset the worktree and could
    // not re-apply them.
    try_git(&f.main, &["reset", "-q", "--hard", &tip]).unwrap();

    let kept = discard_integration_snapshot_keeping_changes(&f.main, SESSION)
        .unwrap()
        .unwrap();

    assert_eq!(kept.commit, changes);
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);
    assert!(list_pinned_integration_snapshots(f.clone.path())
        .unwrap()
        .is_empty());
    assert_eq!(kept_refs(&f), [kept.reference.clone()]);
    assert_eq!(
        list_kept_changes(f.clone.path(), SESSION).unwrap(),
        [changes.clone()]
    );
    // Dropping the snapshot again, as a delete of the session does, leaves
    // the kept ref alone, and so does a prune of what nothing names.
    discard_integration_snapshot(&f.main, SESSION).unwrap();
    try_git(&f.main, &["gc", "-q", "--prune=now"]).unwrap();
    assert_eq!(kept_refs(&f), [kept.reference]);
    try_git(&f.main, &["stash", "apply", "-q", &changes]).unwrap();
    assert_eq!(read(&f.main, "keep.txt"), "keep, edited\n");
}

/// A snapshot of a clean worktree holds no changes, and dropping it keeps
/// nothing.
#[test]
fn a_dropped_snapshot_without_changes_keeps_nothing() {
    let f = Fixture::new();
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();

    assert_eq!(
        discard_integration_snapshot_keeping_changes(&f.main, SESSION).unwrap(),
        None
    );

    assert_eq!(
        try_git(
            &f.main,
            &["for-each-ref", "--format=%(refname)", "refs/staged/"]
        )
        .unwrap(),
        ""
    );
}
