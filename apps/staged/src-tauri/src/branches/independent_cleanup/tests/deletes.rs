//! What a delete does with the commits kept for a session, and what the
//! delete of a landed commit does with a session that was continued after
//! it.
//!
//! Where a test has to see the refs as the delete left them, something
//! holds the session in the registry: the release that follows a delete
//! renews the refs as well, on a thread of its own, and leaves a session
//! that is live to the end of its run.

use std::time::SystemTime;

use super::*;
use crate::timeline::{delete_commit_impl, delete_pending_commit_impl};

impl Fixture {
    /// The one kept ref of the clone.
    fn the_kept_ref(&self) -> git::KeptRef {
        let [kept] = self.kept().try_into().expect("one kept ref");
        kept
    }
}

// ---------------------------------------------------------------------------
// A delete renews the kept commits before the row goes
// ---------------------------------------------------------------------------

/// The sweep at launch runs beside everything else, so a session can be
/// deleted while it runs. Whatever the sweep makes of the row then, the
/// commit the session kept long ago still has a ref afterwards: its time
/// is counted again before the row is deleted, while the row keeps it.
///
/// Here the sweep is at its two worst moments for a delete that counted
/// the time afterwards. One sweep listed the refs before the delete and
/// reads the row the moment it is gone: it finds no row, and deletes the
/// old ref it listed. Another starts at that moment. Neither may take the
/// commit's last ref.
#[test]
fn a_sweep_that_runs_while_a_session_is_deleted_leaves_the_kept_commit_its_ref() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let kept = f.keep_a_commit_long_ago(&session.id);
    // The first sweep has listed the refs, and has yet to read the row.
    let listed = f.kept();
    assert_eq!(listed.len(), 1, "{listed:?}");
    let before = now_seconds();
    let mut swept = false;

    delete_once_integration_has_settled(&f.store, &f.registry, &session.id, || {
        f.store
            .delete_session(&session.id)
            .map_err(|e| e.to_string())?;
        assert!(f.store.get_session(&session.id).unwrap().is_none());
        // So the first sweep lets go of what it listed, if it is there.
        for kept in &listed {
            let _ = git::delete_kept_ref(f.clone.path(), kept);
        }
        sweep_kept_refs_in(&f.store, f.clone.path(), SystemTime::now());
        swept = true;
        Ok(())
    })
    .unwrap();

    assert!(swept, "the sweeps ran while the row was deleted");
    let now_kept = f.the_kept_ref();
    assert_eq!(now_kept.commit, kept.commit, "the commit still has a ref");
    assert!(
        now_kept.kept_at.is_some_and(|at| at >= before),
        "{now_kept:?}"
    );
    f.clone.run_git(&["gc", "-q", "--prune=now"]);
    f.clone.run_git(&["cat-file", "-e", &kept.commit]);
}

/// A delete that is refused has deleted nothing, and renews nothing: the
/// row still keeps the refs, and their names stay as they were.
#[test]
fn a_delete_that_is_refused_leaves_the_kept_commits_time_alone() {
    let f = fixture();
    let session = f.session(Stage::Integrating);
    let kept = f.keep_a_commit_long_ago(&session.id);
    let _run = f.registry.register_external(&session.id);

    deleting::delete_once_integration_has_settled_within(
        &f.store,
        &f.registry,
        &session.id,
        Duration::from_millis(100),
        || Ok(()),
    )
    .unwrap_err();

    assert_eq!(f.kept_refs(), [kept.reference]);
}

/// The command that deletes a session has renewed the refs by the time the
/// row is gone. The session's run is still stopping, so nothing else has
/// touched them yet.
#[test]
fn the_delete_session_command_renews_the_kept_commits_before_the_row_goes() {
    let f = fixture();
    let session = f.session(Stage::Implementing);
    let kept = f.keep_a_commit_long_ago(&session.id);
    let _run = f.registry.register_external(&session.id);
    let app = tauri::test::mock_app();
    let before = now_seconds();

    crate::session_commands::delete_session_impl(&f.registry, &f.store, app.handle(), &session.id)
        .unwrap();

    assert!(f.store.get_session(&session.id).unwrap().is_none());
    let now_kept = f.the_kept_ref();
    assert_eq!(now_kept.commit, kept.commit);
    assert!(
        now_kept.kept_at.is_some_and(|at| at >= before),
        "its time still runs from {LONG_AGO}: {now_kept:?}"
    );
    assert_eq!(f.sweep_kept_from_now(0), [""; 0]);
}

/// The same for the delete of a pending commit, whichever way the session's
/// row goes with it: deleted with the commit, or removed by the store as a
/// session that is not running and has lost its last artifact.
#[test]
fn deleting_a_pending_commit_renews_the_kept_commits_before_the_row_goes() {
    for delete_session in [true, false] {
        let f = fixture();
        let session = f.session(Stage::Stopped);
        let kept = f.keep_a_commit_long_ago(&session.id);
        let commit = f.store.get_commit_by_session(&session.id).unwrap().unwrap();
        // Something is about to write the row, so the release leaves it.
        let _held = f.registry.hold(&session.id);
        let app = tauri::test::mock_app();
        let before = now_seconds();

        delete_pending_commit_impl(
            &f.store,
            &f.registry,
            app.handle(),
            &commit.id,
            delete_session,
        )
        .unwrap();

        assert!(
            f.store.get_session(&session.id).unwrap().is_none(),
            "delete_session: {delete_session}"
        );
        let now_kept = f.the_kept_ref();
        assert_eq!(now_kept.commit, kept.commit);
        assert!(
            now_kept.kept_at.is_some_and(|at| at >= before),
            "delete_session: {delete_session}: its time still runs from {LONG_AGO}: {now_kept:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// When the commit of an earlier landing is deleted
// ---------------------------------------------------------------------------

impl Fixture {
    /// An independent commit session whose commit landed and is the tip of
    /// the branch, and that was continued afterwards: implementing again,
    /// in a side worktree made at that tip. Its one commit row still names
    /// the landing, whose SHA is returned.
    fn continued(&self) -> (Session, String) {
        let session = self.session(Stage::Landed);
        std::fs::write(self.main_worktree.join("landed.txt"), "landed\n").unwrap();
        run_git_in(&self.main_worktree, &["add", "landed.txt"]);
        run_git_in(&self.main_worktree, &["commit", "-q", "-m", "landed"]);
        let sha = run_git_in(&self.main_worktree, &["rev-parse", "HEAD"]);
        let row = self
            .store
            .get_commit_by_session(&session.id)
            .unwrap()
            .unwrap();
        assert!(self
            .store
            .complete_pending_commit_sha(&row.id, &self.branch.id, &sha)
            .unwrap());

        assert!(self
            .store
            .claim_independent_session_restart(&session.id)
            .unwrap());
        assert!(self
            .store
            .finish_independent_session_restart(&session.id, &sha)
            .unwrap());
        let session = self.store.get_session(&session.id).unwrap().unwrap();
        assert_eq!(session.status, SessionStatus::Running);
        assert_eq!(
            session.independent_phase,
            Some(IndependentPhase::Implementing)
        );
        assert!(self.side_worktree(&session.id).is_dir());
        (session, sha)
    }

    fn delete_commit(&self, sha: &str, delete_session: bool) -> Result<(), String> {
        tauri::async_runtime::block_on(delete_commit_impl(
            Arc::clone(&self.registry),
            Arc::clone(&self.store),
            self.branch.id.clone(),
            sha.to_string(),
            Some(delete_session),
        ))
    }

    fn branch_tip_subject(&self) -> String {
        run_git_in(&self.main_worktree, &["log", "-1", "--format=%s"])
    }
}

/// A continued session's commit row names its earlier landing until the
/// next one. Deleting that commit takes the session's row, and the session
/// is implementing again: its run is stopped, as the delete of the session
/// itself stops it, instead of working on with no row to see or stop it
/// by. The worktree is the run's until it ends, and the commits kept for
/// the session have their time from the delete.
#[test]
fn deleting_a_landed_commit_stops_the_run_of_a_session_that_was_continued() {
    let f = fixture();
    let (session, sha) = f.continued();
    let kept = f.keep_a_commit_long_ago(&session.id);
    let run = f.registry.register_external(&session.id);
    let before = now_seconds();

    f.delete_commit(&sha, true).unwrap();

    assert_eq!(
        f.branch_tip_subject(),
        "base",
        "the commit is off the branch"
    );
    assert!(f
        .store
        .get_commit_by_session(&session.id)
        .unwrap()
        .is_none());
    assert!(f.store.get_session(&session.id).unwrap().is_none());
    assert!(run.token().is_cancelled(), "the run was left going");
    let now_kept = f.the_kept_ref();
    assert_eq!(now_kept.commit, kept.commit);
    assert!(
        now_kept.kept_at.is_some_and(|at| at >= before),
        "its time still runs from {LONG_AGO}: {now_kept:?}"
    );

    // The worktree goes when the run has ended.
    assert!(f.side_worktree(&session.id).is_dir());
    drop(run);
    assert_eq!(
        remove_side_worktree_after_run(&f.store, &working_dir(&session), &session.id),
        SideWorktree::Removed
    );
    assert!(!f.knows(&session.id));
}

/// A continued session that is at rest with work that has yet to land:
/// stopped while it implemented again, or back on the queue to land. Its
/// row goes with the commit, deleted with it or removed by the store as a
/// session that lost its last artifact, and nothing is running to remove
/// the side worktree later. It goes with the row, as it does when the
/// session itself is deleted, with the snapshot an unfinished landing
/// left; and the kept commits have their time from the delete.
#[test]
fn deleting_a_landed_commit_removes_the_side_worktree_of_a_continued_session_at_rest() {
    for (waiting_to_land, delete_session) in
        [(false, true), (false, false), (true, true), (true, false)]
    {
        let case = format!("waiting to land: {waiting_to_land}, delete_session: {delete_session}");
        let f = fixture();
        let (session, sha) = f.continued();
        if waiting_to_land {
            assert!(f
                .store
                .park_independent_session_for_integration(&session.id)
                .unwrap());
        } else {
            f.end(&session.id, SessionStatus::Cancelled);
        }
        let kept = f.keep_a_commit_long_ago(&session.id);
        pin_bare_snapshot(&f, &session.id);
        let before = now_seconds();

        f.delete_commit(&sha, delete_session).unwrap();

        assert_eq!(f.branch_tip_subject(), "base", "{case}");
        assert!(
            f.store.get_session(&session.id).unwrap().is_none(),
            "{case}"
        );
        wait_until_gone(&f.side_worktree(&session.id));
        assert!(!f.knows(&session.id), "{case}: {:?}", f.worktrees());
        assert_eq!(f.worktrees(), f.clone_and_branch_worktree(), "{case}");
        assert!(!f.pinned(&session.id), "{case}");
        let now_kept = f.the_kept_ref();
        assert_eq!(now_kept.commit, kept.commit, "{case}");
        assert!(
            now_kept.kept_at.is_some_and(|at| at >= before),
            "{case}: {now_kept:?}"
        );
    }
}

/// A row that outlives the commit keeps what it has. Asked to keep the
/// session, the delete leaves a running one where it is: its run goes on,
/// and its side worktree is still its own.
#[test]
fn a_continued_session_that_outlives_its_commit_keeps_its_run_and_its_side_worktree() {
    let f = fixture();
    let (session, sha) = f.continued();
    let run = f.registry.register_external(&session.id);

    f.delete_commit(&sha, false).unwrap();

    assert_eq!(f.branch_tip_subject(), "base");
    assert!(f
        .store
        .get_commit_by_session(&session.id)
        .unwrap()
        .is_none());
    assert!(f.store.get_session(&session.id).unwrap().is_some());
    assert!(!run.token().is_cancelled());
    assert!(f.side_worktree(&session.id).is_dir());
    assert!(f.knows(&session.id));
}

/// A session that landed and was not continued holds nothing by then. Its
/// commit is deleted as it always was, with its row.
#[test]
fn deleting_the_commit_of_a_session_that_only_landed_deletes_its_row() {
    let f = fixture();
    let session = f.session(Stage::Landed);
    assert_eq!(
        remove_side_worktree_after_run(&f.store, &working_dir(&session), &session.id),
        SideWorktree::Removed
    );
    std::fs::write(f.main_worktree.join("landed.txt"), "landed\n").unwrap();
    run_git_in(&f.main_worktree, &["add", "landed.txt"]);
    run_git_in(&f.main_worktree, &["commit", "-q", "-m", "landed"]);
    let sha = run_git_in(&f.main_worktree, &["rev-parse", "HEAD"]);
    let row = f.store.get_commit_by_session(&session.id).unwrap().unwrap();
    assert!(f
        .store
        .complete_pending_commit_sha(&row.id, &f.branch.id, &sha)
        .unwrap());

    f.delete_commit(&sha, true).unwrap();

    assert_eq!(f.branch_tip_subject(), "base");
    assert!(f.store.get_commit(&row.id).unwrap().is_none());
    assert!(f.store.get_session(&session.id).unwrap().is_none());
    assert_eq!(f.worktrees(), f.clone_and_branch_worktree());
}
