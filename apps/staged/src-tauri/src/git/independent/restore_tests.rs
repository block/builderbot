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

impl Damage {
    /// What the restore took out of the worktree is under a ref: nothing
    /// the turn, or anyone else, left there is only gone.
    fn assert_held_by_a_ref(
        self,
        start: Start,
        f: &Fixture,
        set_aside: Option<&SetAside>,
        head_before: &str,
        case: &str,
    ) {
        let uncommitted = self.stopped_mid_cherry_pick
            || self.extra_uncommitted_changes
            || self.new_untracked_files;
        if !uncommitted && !self.commits_made {
            assert_eq!(set_aside, None, "nothing but the snapshot's own: {case}");
            return;
        }
        let set_aside = set_aside.unwrap_or_else(|| panic!("nothing was set aside: {case}"));
        let refs = kept_refs(f);
        if !uncommitted {
            // Only the commits, which the reset took off the branch.
            assert_eq!(set_aside.changes, None, "{case}");
            assert_eq!(set_aside.paths, [""; 0], "{case}");
            let [kept] = set_aside.commits.as_slice() else {
                panic!("{case}: {set_aside:?}");
            };
            assert_eq!(kept.commit, head_before, "{case}");
            assert!(refs.contains(&kept.reference), "{case}");
            return;
        }
        let kept = set_aside
            .changes
            .as_ref()
            .unwrap_or_else(|| panic!("no commit of the uncommitted work: {case}"));
        assert!(refs.contains(&kept.reference), "{case}");
        let held = |revision: &str, path: &str| {
            try_git(
                &f.main,
                &["show", &format!("{}{revision}:{path}", kept.commit)],
            )
            .unwrap_or_else(|e| panic!("{path} is not held, {case}: {e}"))
        };
        // Made on where `HEAD` was, so the commits are held with it.
        assert_eq!(
            run_git_in(&f.main, &["rev-parse", &format!("{}^1", kept.commit)]),
            head_before,
            "{case}"
        );
        if self.extra_uncommitted_changes {
            assert_eq!(
                held("", "keep.txt"),
                "keep, overwritten by the turn\n",
                "{case}"
            );
            assert_eq!(
                held("", "other.txt"),
                "other, overwritten by the turn\n",
                "{case}"
            );
            assert_eq!(
                held("^2", "dir/extra.rs"),
                "left staged\n",
                "the index: {case}"
            );
            let shared = if self.stopped_mid_cherry_pick {
                "one\nresolved again\nthree\n"
            } else {
                "one\nhalf resolved\nthree\n"
            };
            assert_eq!(held("", "shared.txt"), shared, "{case}");
            if start.has_staged_changes() {
                assert_eq!(
                    held("^3", "staged-new.txt"),
                    "overwritten by the turn\n",
                    "untracked by then: {case}"
                );
            }
            for path in ["keep.txt", "other.txt", "dir/extra.rs", "shared.txt"] {
                assert!(set_aside.paths.iter().any(|p| p == path), "{path}: {case}");
            }
        } else if self.stopped_mid_cherry_pick {
            // The conflict as it stood, markers and all.
            assert!(held("", "shared.txt").contains("<<<<<<<"), "{case}");
            assert!(set_aside.paths.iter().any(|p| p == "shared.txt"), "{case}");
        }
        if self.new_untracked_files {
            assert_eq!(held("^3", "turn-output.log"), "log\n", "{case}");
            assert_eq!(held("^3", "turn-dir/deep/file.txt"), "file\n", "{case}");
            assert_eq!(held("^3", "dir/turn-file.txt"), "file\n", "{case}");
        }
    }
}

/// Every combination of damage against one starting state. The worktree is
/// used for all of them in turn, which only works if each restore really
/// does put everything back. What each takes out of the worktree is not
/// the turn's for certain (an editor can write there too), so it is
/// discarded from the worktree and held by a ref.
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
        damage.assert_held_by_a_ref(start, &f, set_aside.as_ref(), &head_before, &case);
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

    let RestoreOutcome::HeadLeftAlone {
        tip: pinned_tip,
        aborted,
        head,
        why,
        set_aside: Some(set_aside),
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(pinned_tip, tip);
    assert_eq!(aborted, Some(GitOperation::CherryPick));
    assert_eq!(head, put);
    assert_eq!(why, HeadLeftAlone::DoesNotDescendFromTip);
    // Ending the pick took the conflict out of the worktree, so the
    // worktree as it stood was kept first.
    let kept = set_aside.changes.expect("the stopped pick was not kept");
    assert!(
        try_git(&f.main, &["show", &format!("{}:shared.txt", kept.commit)])
            .unwrap()
            .contains("<<<<<<<")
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
            set_aside: None,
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
            set_aside: None,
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
            set_aside: None,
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
        set_aside: Some(set_aside),
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    // The stopped pick is held; the untracked file is not, and stays.
    assert!(set_aside.changes.is_some());
    assert_eq!(set_aside.paths, ["shared.txt"]);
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
            set_aside: None,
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
            set_aside: None,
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

    // Nothing but what the failed restore kept, which is not the
    // snapshot's to take: the commit it was about to reset off the branch.
    assert_eq!(
        try_git(
            &f.main,
            &["for-each-ref", "--format=%(refname)", "refs/staged/"]
        )
        .unwrap()
        .lines()
        .collect::<Vec<_>>(),
        kept_refs(&f)
    );
    assert_eq!(kept_refs(&f).len(), 1);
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

/// Have the snapshot record where the branch was left without a restore
/// having run at all, for a test of what the first one does.
fn record_left_at_by_a_failed_restore_that_changed_nothing(f: &Fixture) {
    super::snapshot::record_branch_left_at(&f.main, BRANCH, SESSION).unwrap();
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
/// and B's work is not A's to throw away: the worktree goes back to how
/// A's turn found it, and the edit and the new file are in a commit that
/// gives them back.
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
    assert_eq!(removed_untracked, ["next-session/new.txt"]);
    // `keep.txt` is as the snapshot has it, so it is not B's.
    assert_eq!(set_aside.paths, ["next-session/new.txt", "other.txt"]);

    // Both are in the commit, under a ref that outlasts the snapshot.
    let kept = set_aside.changes.expect("B's work was not kept");
    assert!(kept_refs(&f).contains(&kept.reference));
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
    assert_eq!(
        try_git(
            &f.main,
            &["show", &format!("{}^3:next-session/new.txt", kept.commit)]
        )
        .unwrap(),
        "new, and not committed yet\n"
    );
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);

    // The worktree is as A's turn found it.
    assert_eq!(State::of(&f.main), started);

    // And the commit gives B's work back, the new file with it, the way
    // the row's text says.
    try_git(&f.main, &["checkout", &kept.commit, "--", "other.txt"]).unwrap();
    try_git(
        &f.main,
        &[
            "checkout",
            &format!("{}^3", kept.commit),
            "--",
            "next-session/new.txt",
        ],
    )
    .unwrap();
    assert_eq!(
        read(&f.main, "other.txt"),
        "other, half done by the next session\n"
    );
    assert_eq!(
        read(&f.main, "next-session/new.txt"),
        "new, and not committed yet\n"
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
    let kept = set_aside.changes.expect("the edit was not kept");
    try_git(&f.main, &["checkout", "--", "keep.txt"]).unwrap();
    try_git(&f.main, &["stash", "apply", "-q", &kept.commit]).unwrap();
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

/// Neither is what the snapshot had staged and an agent only unstaged to
/// get its pick through: the same content, which the restore stages again.
#[test]
fn the_snapshots_changes_unstaged_are_not_set_aside() {
    let f = Fixture::new();
    f.implement();
    f.land_a_conflicting_commit();
    Start::Mixed.set_up(&f.main);
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    // `staged-new.txt` is an untracked file after this, and `gone.txt` a
    // file deleted and not staged.
    try_git(&f.main, &["reset", "-q"]).unwrap();

    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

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
/// stop the re-apply half way, after the reset. Nobody can tell whose it
/// is, so it is kept in a commit before it is taken out of the way, and
/// the restore goes through.
#[test]
fn an_untracked_file_in_the_way_of_the_re_apply_is_set_aside() {
    let f = Fixture::new();
    f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "staged-new.txt", "new and staged\n");
    try_git(&f.main, &["add", "staged-new.txt"]).unwrap();
    let started = State::of(&f.main);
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

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        removed_untracked,
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(removed_untracked, ["staged-new.txt"]);
    assert_eq!(set_aside.paths, ["other.txt", "staged-new.txt"]);
    let kept = set_aside.changes.expect("the file in the way was not kept");
    assert_eq!(
        try_git(
            &f.main,
            &["show", &format!("{}^3:staged-new.txt", kept.commit)]
        )
        .unwrap(),
        "someone else's file of that name\n"
    );
    assert_eq!(
        try_git(&f.main, &["show", &format!("{}:other.txt", kept.commit)]).unwrap(),
        "other, edited since\n"
    );
    assert_eq!(read(&f.main, "staged-new.txt"), "new and staged\n");
    assert_eq!(State::of(&f.main), started);
}

/// An untracked file where the tip has a tracked one is written over by
/// the reset itself. That takes an index with the file taken out of it,
/// which `git rm --cached` leaves. The file is kept first.
#[test]
fn an_untracked_file_the_reset_would_write_over_is_set_aside() {
    let f = Fixture::new();
    f.implement();
    f.land_a_conflicting_commit();
    let started = State::of(&f.main);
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

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    let kept = set_aside.changes.expect("the untracked file was not kept");
    assert_eq!(
        try_git(&f.main, &["show", &format!("{}^3:keep.txt", kept.commit)]).unwrap(),
        "kept out of git, and edited\n"
    );
    assert_eq!(State::of(&f.main), started);
}

/// A repository nested in the worktree is the one thing no commit can
/// hold. Where the restore would write over it, the restore stops before
/// it has changed anything; anywhere else it is left where it is.
#[test]
fn a_nested_repository_in_the_way_stops_the_restore_before_it_changes_anything() {
    let f = Fixture::new();
    f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "staged-new/file.txt", "new and staged\n");
    try_git(&f.main, &["add", "staged-new/file.txt"]).unwrap();
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["reset", "-q", "--hard", &tip]).unwrap();
    for nested in ["staged-new", "elsewhere"] {
        let nested = f.main.join(nested);
        std::fs::create_dir_all(&nested).unwrap();
        try_git(&nested, &["init", "-q"]).unwrap();
        write(&nested, "inside.txt", "inside\n");
    }
    write(&f.main, "other.txt", "other, edited since\n");
    let before = State::of(&f.main);

    let failed =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap_err();

    assert!(failed.to_string().contains("staged-new/"), "{failed}");
    assert_eq!(failed.set_aside, None, "nothing had been changed");
    assert_eq!(State::of(&f.main), before, "nothing was touched");
    assert_eq!(kept_refs(&f), [""; 0]);
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());

    // Out of the way, the restore goes through, sets the edit aside, and
    // leaves the other repository alone.
    std::fs::remove_dir_all(f.main.join("staged-new")).unwrap();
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
    assert_eq!(read(&f.main, "elsewhere/inside.txt"), "inside\n");
    std::fs::remove_dir_all(f.main.join("elsewhere")).unwrap();
    assert_eq!(State::of(&f.main), started);
}

/// Unmerged files with no operation in progress to abort are someone's
/// merge by hand. An index with them in it cannot be stashed, so they are
/// kept as the files are, markers and all.
#[test]
fn unmerged_files_with_nothing_in_progress_are_set_aside() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    record_left_at_by_a_failed_restore(&f);
    // `-n` applies the change and records no pick to go back to.
    try_git(&f.main, &["cherry-pick", "-n", &second]).expect_err("the pick did not conflict");
    assert_eq!(operation_in_progress(&f.main).unwrap(), None);
    let conflict = read(&f.main, "shared.txt");
    assert!(conflict.contains("<<<<<<<"));

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert!(set_aside.paths.iter().any(|path| path == "shared.txt"));
    let kept = set_aside.changes.expect("the merge by hand was not kept");
    assert_eq!(
        try_git(&f.main, &["show", &format!("{}:shared.txt", kept.commit)]).unwrap(),
        conflict
    );
    assert_eq!(State::of(&f.main), started);
}

// ---------------------------------------------------------------------------
// The three ways a restore that did not hold the worktree used to lose work
// ---------------------------------------------------------------------------

/// The first: work staged under a pick that stopped. Ending the pick is
/// what discards it, so a look at the worktree after the abort finds
/// nothing to set aside. It is kept before the abort.
#[test]
fn work_staged_under_a_stopped_pick_is_kept_before_the_pick_is_ended() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["checkout", "--", "keep.txt"]).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    record_left_at_by_a_failed_restore(&f);
    // The worktree was given up with the pick still stopped. Someone
    // works there since, and stages what they did.
    write(&f.main, "other.txt", "other, staged since\n");
    write(&f.main, "since/new.txt", "new, and staged since\n");
    try_git(&f.main, &["add", "other.txt", "since/new.txt"]).unwrap();

    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        aborted,
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(aborted, Some(GitOperation::CherryPick));
    for path in ["other.txt", "since/new.txt"] {
        assert!(set_aside.paths.iter().any(|p| p == path), "{path}");
    }
    let kept = set_aside.changes.expect("the staged work was not kept");
    // In the commit's index, as it was staged.
    assert_eq!(
        try_git(&f.main, &["show", &format!("{}^2:other.txt", kept.commit)]).unwrap(),
        "other, staged since\n"
    );
    assert_eq!(
        try_git(
            &f.main,
            &["show", &format!("{}^2:since/new.txt", kept.commit)]
        )
        .unwrap(),
        "new, and staged since\n"
    );
    assert_eq!(State::of(&f.main), started);
}

/// The second: the restore takes the snapshot's untracked files out of
/// the index itself, where an agent's `git add -A` had put them, before
/// anything else. Read after that, the index shows a staged deletion the
/// restore made, which is nobody's work. A restore nobody asked for must
/// not take it for some and give up with the index already changed.
#[test]
fn the_restores_own_untracking_is_not_taken_for_someones_work() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    f.land_a_conflicting_commit();
    write(&f.main, "notes.txt", "the user's notes\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    // The turn commits the user's untracked file with its pick.
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    try_git(&f.main, &["add", "notes.txt"]).unwrap();
    try_git(&f.main, &["commit", "-q", "--amend", "--no-edit"]).unwrap();
    record_left_at_by_a_failed_restore_that_changed_nothing(&f);
    let before = State::of(&f.main);
    let kept_before = kept_refs(&f);

    let outcome = restore_with(
        &f.main,
        BRANCH,
        SESSION,
        SinceSnapshot::ReleasedUnattended,
        LOCK_WAIT,
    )
    .unwrap();

    // Nothing uncommitted is in the worktree, so there is nothing to tell
    // anyone about and the restore goes through.
    let RestoreOutcome::Restored { set_aside, .. } = outcome else {
        panic!("{outcome:?}: {before:?}");
    };
    assert_eq!(set_aside.and_then(|set_aside| set_aside.changes), None);
    assert_eq!(kept_refs(&f).len(), kept_before.len() + 1, "the commit");
    assert_eq!(read(&f.main, "notes.txt"), "the user's notes\n");
    assert_eq!(State::of(&f.main), started);
}

/// And with work there for real, the unattended restore that gives up has
/// changed nothing: the index still has the file in it.
#[test]
fn an_unattended_restore_that_gives_up_has_not_touched_the_index() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    f.land_a_conflicting_commit();
    write(&f.main, "notes.txt", "the user's notes\n");
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    try_git(&f.main, &["add", "notes.txt"]).unwrap();
    try_git(&f.main, &["commit", "-q", "--amend", "--no-edit"]).unwrap();
    record_left_at_by_a_failed_restore_that_changed_nothing(&f);
    write(&f.main, "other.txt", "other, edited since\n");
    let before = State::of(&f.main);
    let kept_before = kept_refs(&f);

    let outcome = restore_with(
        &f.main,
        BRANCH,
        SESSION,
        SinceSnapshot::ReleasedUnattended,
        LOCK_WAIT,
    )
    .unwrap();

    assert!(
        matches!(
            &outcome,
            RestoreOutcome::HeadLeftAlone {
                why: HeadLeftAlone::UncommittedWorkSince { paths },
                set_aside: None,
                ..
            } if paths == &["other.txt"]
        ),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), before, "nothing was touched");
    assert_eq!(kept_refs(&f), kept_before);
}

/// The third: a restore that fails after it kept something still says
/// what it kept. The failure may have come after the worktree was
/// changed, and then the commit is the only place the work is.
#[test]
fn a_restore_that_fails_after_keeping_work_still_names_what_it_kept() {
    let f = Fixture::new();
    f.implement();
    let tip = f.land_a_conflicting_commit();
    write(&f.main, "keep.txt", "keep, edited\n");
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["reset", "-q", "--hard", &tip]).unwrap();
    write(&f.main, "other.txt", "other, edited since\n");
    write(&f.main, "since.txt", "new since\n");
    // The index is locked for good: the capture reads through a copy and
    // goes through, and the reset after it cannot.
    let lock = index_lock_of(&f.main);
    std::fs::write(&lock, "").unwrap();

    let failed = restore_with(
        &f.main,
        BRANCH,
        SESSION,
        SinceSnapshot::Released,
        Duration::from_millis(300),
    )
    .unwrap_err();
    std::fs::remove_file(&lock).unwrap();

    assert!(failed.to_string().contains("index.lock"), "{failed}");
    let set_aside = failed.set_aside.expect("the error lost what was kept");
    assert_eq!(set_aside.paths, ["other.txt", "since.txt"]);
    let kept = set_aside.changes.expect("no commit of the work");
    assert_eq!(kept_refs(&f), [kept.reference.clone()]);
    assert_eq!(
        try_git(&f.main, &["show", &format!("{}:other.txt", kept.commit)]).unwrap(),
        "other, edited since\n"
    );
    assert_eq!(
        try_git(&f.main, &["show", &format!("{}^3:since.txt", kept.commit)]).unwrap(),
        "new since\n"
    );
    // The new file went before the reset that failed: the commit is the
    // only place it is.
    assert!(!f.main.join("since.txt").exists());

    // Tried again over what is left, the restore finishes, and what it
    // keeps this time is a commit of its own.
    let outcome =
        restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Released, LOCK_WAIT).unwrap();
    assert!(
        matches!(outcome, RestoreOutcome::Restored { .. }),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), started);
    assert!(kept_refs(&f).contains(&kept.reference));
}

/// A restore tried again over a worktree nothing has touched keeps the
/// one commit, not one a try.
#[test]
fn a_restore_tried_again_over_the_same_worktree_keeps_one_commit() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");

    record_left_at_by_a_failed_restore(&f);
    let kept = kept_refs(&f);
    assert_eq!(kept.len(), 1);
    record_left_at_by_a_failed_restore(&f);

    assert_eq!(kept_refs(&f), kept);
}

/// The capture must not miss an edit made in the same second as the last
/// git command: git trusts a file's time against its index's, and a copy
/// of the index with a newer time would pass the edit for unchanged.
#[test]
fn an_edit_made_in_the_same_second_as_the_last_git_command_is_captured() {
    let f = Fixture::new();
    f.implement();
    f.land_a_conflicting_commit();
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    // Same size as what is there, so that only the time can tell.
    try_git(&f.main, &["status"]).unwrap();
    assert_eq!(read(&f.main, "other.txt"), "other\n");
    write(&f.main, "other.txt", "OTHER\n");

    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    let kept = set_aside.changes.expect("the edit was not kept");
    assert_eq!(
        try_git(&f.main, &["show", &format!("{}:other.txt", kept.commit)]).unwrap(),
        "OTHER\n"
    );
    assert_eq!(State::of(&f.main), started);
}

/// A restore nobody asked for has no one to tell what it set aside. Where
/// there is something, it changes nothing and leaves the snapshot pinned
/// for a restore that can say.
#[test]
fn an_unattended_restore_leaves_work_in_the_worktree_where_it_is() {
    let f = Fixture::new();
    let (first, _) = f.implement();
    f.land_a_conflicting_commit();
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &first]).unwrap();
    let left_at = get_head_sha(&f.main).unwrap();
    record_left_at_by_a_failed_restore(&f);
    write(
        &f.main,
        "other.txt",
        "other, edited while Staged was closed\n",
    );
    let before = State::of(&f.main);
    let kept_before = kept_refs(&f);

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
                set_aside: None,
                ..
            } if paths == &["other.txt"]
        ),
        "{outcome:?}"
    );
    assert_eq!(State::of(&f.main), before, "nothing was touched");
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());
    assert_eq!(kept_refs(&f), kept_before);

    // With nothing uncommitted to set aside it restores like any other.
    // The turn's commit comes off the branch, and stays under its ref.
    try_git(&f.main, &["checkout", "--", "other.txt"]).unwrap();
    let outcome = unattended();
    let RestoreOutcome::Restored {
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(set_aside.changes, None);
    assert_eq!(
        set_aside
            .commits
            .iter()
            .map(|kept| kept.commit.as_str())
            .collect::<Vec<_>>(),
        [left_at.as_str()]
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

// ---------------------------------------------------------------------------
// Untracked files that change under the capture
// ---------------------------------------------------------------------------

/// A Stop kills the agent as one process, and a test run it had started
/// goes on for a moment: it deletes a temporary file, and the directory
/// another was in, after the capture has listed them and before it reads
/// them. A file that is gone has nothing to keep, so the restore goes on:
/// the worktree is put back, and the file that is still there is held.
#[test]
fn an_untracked_file_that_goes_while_it_is_captured_does_not_fail_the_restore() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    write(&f.main, "tmp/vanishes.tmp", "a test run's scratch file\n");
    write(
        &f.main,
        "tmp-dir/vanishes.tmp",
        "another, with its directory\n",
    );
    write(&f.main, "tmp/stays.txt", "made during the turn\n");
    let main = f.main.clone();
    super::capture::seams::after_the_next_listing(move || {
        std::fs::remove_file(main.join("tmp/vanishes.tmp")).unwrap();
        std::fs::remove_dir_all(main.join("tmp-dir")).unwrap();
    });

    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT)
        .expect("a file that went under the capture failed the restore");

    let RestoreOutcome::Restored {
        aborted,
        removed_untracked,
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(aborted, Some(GitOperation::CherryPick));
    assert_eq!(removed_untracked, ["tmp/stays.txt"]);
    assert_eq!(set_aside.untracked, ["tmp/stays.txt"]);
    assert!(
        !set_aside.paths.iter().any(|path| path.contains("vanishes")),
        "{:?}",
        set_aside.paths
    );
    let kept = set_aside.changes.expect("what was there was not kept");
    assert_eq!(
        try_git(
            &f.main,
            &["show", &format!("{}^3:tmp/stays.txt", kept.commit)]
        )
        .unwrap(),
        "made during the turn\n"
    );
    assert_eq!(
        try_git(
            &f.main,
            &[
                "ls-tree",
                "-r",
                "--name-only",
                &format!("{}^3", kept.commit)
            ]
        )
        .unwrap(),
        "tmp/stays.txt\n"
    );
    assert_eq!(State::of(&f.main), started);
    assert_eq!(pinned_integration_snapshot(&f.main, SESSION).unwrap(), None);
}

/// The same when every new untracked file has gone by then: there is no
/// tree of them to write, and the stopped pick is still kept and cleared.
#[test]
fn every_untracked_file_going_while_it_is_captured_leaves_none_to_keep() {
    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    write(&f.main, "scratch.tmp", "a test run's scratch file\n");
    let main = f.main.clone();
    super::capture::seams::after_the_next_listing(move || {
        std::fs::remove_file(main.join("scratch.tmp")).unwrap();
    });

    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT)
        .expect("a file that went under the capture failed the restore");

    let RestoreOutcome::Restored {
        removed_untracked,
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(removed_untracked, [""; 0]);
    assert_eq!(set_aside.untracked, [""; 0]);
    let kept = set_aside.changes.expect("the stopped pick was not kept");
    try_git(
        &f.main,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{}^3", kept.commit),
        ],
    )
    .expect_err("a commit of untracked files was written with none to hold");
    assert_eq!(State::of(&f.main), started);
}

/// A file that is there and cannot be read is the other case, and it must
/// not be passed over: the restore removes the untracked files it
/// captured, so one it could not capture would be at risk. The restore
/// stops before it changes anything, and goes through once the file can be
/// read.
#[cfg(unix)]
#[test]
fn an_untracked_file_that_cannot_be_read_stops_the_restore_before_it_changes_anything() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let (_, second) = f.implement();
    f.land_a_conflicting_commit();
    let started = State::of(&f.main);
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    try_git(&f.main, &["cherry-pick", &second]).expect_err("the pick did not stop");
    write(&f.main, "readable.txt", "made during the turn\n");
    write(&f.main, "locked/secret.txt", "cannot be read\n");
    let before = State::of(&f.main);
    let secret = f.main.join("locked/secret.txt");
    let set_mode = |mode: u32| {
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o000);
    if std::fs::read(&secret).is_ok() {
        // Whoever runs this can read anything, so there is nothing to show.
        set_mode(0o644);
        return;
    }

    let failed = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT)
        .expect_err("a file that could not be captured was passed over");

    set_mode(0o644);
    assert!(failed.to_string().contains("locked/secret.txt"), "{failed}");
    assert_eq!(failed.set_aside, None, "nothing had been changed");
    assert_eq!(State::of(&f.main), before, "nothing was touched");
    assert_eq!(kept_refs(&f), [""; 0]);
    assert!(pinned_integration_snapshot(&f.main, SESSION)
        .unwrap()
        .is_some());

    // Readable, it is captured with the rest.
    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();
    let RestoreOutcome::Restored {
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(set_aside.untracked, ["locked/secret.txt", "readable.txt"]);
    let kept = set_aside.changes.unwrap();
    assert_eq!(
        try_git(
            &f.main,
            &["show", &format!("{}^3:locked/secret.txt", kept.commit)]
        )
        .unwrap(),
        "cannot be read\n"
    );
    assert_eq!(State::of(&f.main), started);
}

/// What a restore set aside says where in the kept commit each path is:
/// in its tree, in its third parent, or nowhere, for a tracked file that
/// had been deleted. Whoever tells the user how to get the work back
/// names only paths a command can take.
#[test]
fn what_was_set_aside_says_where_in_the_commit_each_path_is() {
    let f = Fixture::new();
    f.implement();
    f.land_a_conflicting_commit();
    snapshot_uncommitted_changes(&f.main, SESSION).unwrap();
    write(&f.main, "other.txt", "other, edited since\n");
    write(&f.main, "new.txt", "new since\n");
    std::fs::remove_file(f.main.join("gone.txt")).unwrap();

    let outcome = restore_with(&f.main, BRANCH, SESSION, SinceSnapshot::Held, LOCK_WAIT).unwrap();

    let RestoreOutcome::Restored {
        set_aside: Some(set_aside),
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(set_aside.paths, ["gone.txt", "new.txt", "other.txt"]);
    assert_eq!(set_aside.untracked, ["new.txt"]);
    assert_eq!(set_aside.deleted, ["gone.txt"]);
    let kept = set_aside.changes.unwrap().commit;
    try_git(&f.main, &["cat-file", "-e", &format!("{kept}:other.txt")]).unwrap();
    try_git(&f.main, &["cat-file", "-e", &format!("{kept}^3:new.txt")]).unwrap();
    try_git(&f.main, &["cat-file", "-e", &format!("{kept}:gone.txt")])
        .expect_err("a deleted file is in the commit's tree");
}
