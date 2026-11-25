//! What a launch does for an integration no run settled: on a real clone,
//! with the branch's worktree left in the middle of the cherry-pick an
//! agent was stopped in.

use std::path::Path;
use std::sync::Arc;

use super::*;
use crate::git::independent_fixture::{read, try_git, write, Fixture as Repo, State};
use crate::store::{self, CompletionReason};

/// A session that was landing its commits when its run went away.
struct Lab {
    repo: Repo,
    store: Arc<Store>,
    branch: store::Branch,
    session_id: String,
    /// The branch's worktree as the integration turn found it.
    before: State,
}

/// The branch has moved since the session's base, the user has a change of
/// their own in the branch's worktree, and the session's agent was part
/// way through its cherry-pick, stopped on a conflict, when the process
/// went. The row is `running` in the integrating phase, and the snapshot
/// the turn pinned is still in the clone.
fn lab() -> Lab {
    let repo = Repo::new();
    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&branch.project_id, repo.main.to_str().unwrap())
        .with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();

    let mut session = Session::new_running("parallel", &repo.side)
        .with_agent("conversation-1")
        .as_independent()
        .with_branch(&branch.id);
    // The process that owned the run is gone.
    session.owner_pid = None;
    session.independent_phase = Some(IndependentPhase::Integrating);
    store.create_session(&session).unwrap();
    let commit = store::Commit::new_pending(&branch.id).with_session(&session.id);
    store.create_commit(&commit).unwrap();

    let (first, second) = repo.implement();
    repo.land_a_conflicting_commit();
    write(&repo.main, "keep.txt", "the user's own change\n");
    write(&repo.main, "untracked-before.txt", "was here\n");
    let before = State::of(&repo.main);

    // The turn: the snapshot, then the agent's cherry-pick, whose second
    // commit conflicts with what landed meanwhile.
    git::snapshot_uncommitted_changes(&repo.main, &session.id).unwrap();
    let picked = try_git(&repo.main, &["cherry-pick", &first, &second]);
    assert!(picked.is_err(), "the second commit conflicts");
    assert_eq!(
        git::operation_in_progress(&repo.main).unwrap(),
        Some(git::GitOperation::CherryPick)
    );
    write(&repo.main, "made-by-the-turn.txt", "untracked\n");

    Lab {
        repo,
        store,
        branch,
        session_id: session.id,
        before,
    }
}

impl Lab {
    fn row(&self) -> Session {
        self.store.get_session(&self.session_id).unwrap().unwrap()
    }

    fn pinned(&self) -> bool {
        git::pinned_integration_snapshot(&self.repo.main, &self.session_id)
            .unwrap()
            .is_some()
    }

    /// The run's end as the quit's sweep writes it for a run that outlasts
    /// the quit's budget: ended, and never settled.
    fn end_by_quit(&self) {
        assert!(self
            .store
            .transition_from_running(
                &self.session_id,
                SessionStatus::Cancelled,
                None,
                Some(&CompletionReason::AppQuit),
            )
            .unwrap());
    }

    /// The branch's worktree is as the turn found it: the tip, the user's
    /// change, and no cherry-pick. The file the turn left untracked is
    /// still there, since nothing says any more that the turn made it.
    fn assert_main_restored(&self) {
        assert_eq!(git::operation_in_progress(&self.repo.main).unwrap(), None);
        assert_eq!(read(&self.repo.main, "keep.txt"), "the user's own change\n");
        assert_eq!(read(&self.repo.main, "untracked-before.txt"), "was here\n");
        assert_eq!(read(&self.repo.main, "made-by-the-turn.txt"), "untracked\n");
        std::fs::remove_file(self.repo.main.join("made-by-the-turn.txt")).unwrap();
        assert_eq!(State::of(&self.repo.main), self.before);
    }

    fn assert_main_mid_cherry_pick(&self) {
        assert_eq!(
            git::operation_in_progress(&self.repo.main).unwrap(),
            Some(git::GitOperation::CherryPick)
        );
    }
}

// ---------------------------------------------------------------------------
// A dead owner's integration
// ---------------------------------------------------------------------------

/// A crash leaves the row `running` in the integrating phase. The
/// dead-owner recovery puts the branch's worktree back from the pinned
/// snapshot before it ends the row, then ends it as the quit would have
/// and returns the session to the phase that waits for the branch. The
/// integration is not recorded.
#[test]
fn a_dead_owners_integration_is_put_back_and_waits_for_the_branch_again() {
    let lab = lab();
    let app = tauri::test::mock_app();

    crate::session_runner::recover_dead_sessions_with(
        Arc::clone(&lab.store),
        app.handle().clone(),
        |_, _, _| false,
    );

    lab.assert_main_restored();
    assert!(!lab.pinned(), "the restore let the snapshot go");
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Error);
    assert_eq!(row.completion_reason, Some(CompletionReason::AppQuit));
    assert_eq!(
        row.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(row.error_message, None);
    let commit = lab
        .store
        .get_commit_by_session(&lab.session_id)
        .unwrap()
        .unwrap();
    assert_eq!(commit.sha, None, "never recorded as landed");
    // The side worktree still has what the next attempt lands.
    assert!(lab.repo.side.join("feature.txt").is_file());
}

/// The restore comes while the row is still `running`, which is what
/// keeps the branch's queue from starting anything in the worktree.
#[test]
fn the_restore_of_a_dead_owners_integration_holds_the_row_running() {
    let lab = lab();

    let held = restore_before_ending(&lab.store, &lab.row()).expect("an integration");

    assert_eq!(held.recovered, Recovered::Restored);
    assert_eq!(lab.row().status, SessionStatus::Running);
    assert_eq!(
        lab.row().independent_phase,
        Some(IndependentPhase::Integrating)
    );
    drop(held);
    lab.assert_main_restored();
}

/// The recovery acts on a snapshot of the row. A row that has since been
/// recovered, re-queued and claimed again is a live integration in the
/// same worktree, and is not touched.
#[test]
fn a_row_that_moved_on_since_it_was_read_is_not_restored() {
    let lab = lab();
    let stale = lab.row();
    // Another instance's recovery ended it, and this process claimed it.
    lab.end_by_quit();
    assert!(lab
        .store
        .requeue_independent_session_for_integration(&lab.session_id)
        .unwrap());
    assert!(lab
        .store
        .claim_independent_session_for_integration(&lab.session_id)
        .unwrap());
    assert_eq!(lab.row().owner_pid, Some(std::process::id()));

    assert!(restore_before_ending(&lab.store, &stale).is_none());

    lab.assert_main_mid_cherry_pick();
    assert!(lab.pinned());
}

/// Only an integration is restored: a session that was implementing in its
/// side worktree left the branch's worktree alone.
#[test]
fn a_dead_owners_implementation_has_nothing_to_put_back() {
    let lab = lab();
    let mut implementing = lab.row();
    implementing.independent_phase = Some(IndependentPhase::Implementing);

    assert!(restore_before_ending(&lab.store, &implementing).is_none());
    lab.assert_main_mid_cherry_pick();
}

/// A branch that was moved off the snapshot's tip by something else is
/// left where it is, and the row says so.
#[test]
fn a_restore_that_cannot_be_done_is_reported_on_the_row() {
    let lab = lab();
    try_git(&lab.repo.main, &["cherry-pick", "--abort"]).unwrap();
    try_git(&lab.repo.main, &["checkout", "-q", "--detach"]).unwrap();
    let app = tauri::test::mock_app();

    crate::session_runner::recover_dead_sessions_with(
        Arc::clone(&lab.store),
        app.handle().clone(),
        |_, _, _| false,
    );

    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Error);
    let error = row.error_message.expect("what is wrong");
    assert!(error.contains("detached HEAD"), "{error}");
    assert!(error.contains("needs attention"), "{error}");
    assert!(lab.pinned(), "kept for the next attempt's restore");
    assert_eq!(
        row.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
}

// ---------------------------------------------------------------------------
// The launch pass
// ---------------------------------------------------------------------------

/// A quit that did not wait for the run leaves the row ended as
/// `app_quit` in the integrating phase, with the branch's worktree in the
/// middle of the cherry-pick and the snapshot pinned. The launch pass puts
/// the worktree back and returns the session to the waiting phase, where
/// the launch resume re-queues it.
#[test]
fn the_launch_pass_restores_an_integration_a_quit_left_unsettled() {
    let lab = lab();
    lab.end_by_quit();

    let moved = recover_interrupted_integrations(&lab.store);

    assert_eq!(moved, std::slice::from_ref(&lab.session_id));
    lab.assert_main_restored();
    assert!(!lab.pinned());
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Cancelled);
    assert_eq!(row.completion_reason, Some(CompletionReason::AppQuit));
    assert_eq!(
        row.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    // Nothing is left for a second pass.
    assert!(recover_interrupted_integrations(&lab.store).is_empty());
}

/// The usual quit: the run settled its turn before the process went, so
/// nothing is pinned and the worktree is not touched. The session still
/// goes back to the waiting phase.
#[test]
fn the_launch_pass_moves_a_settled_integration_without_touching_the_worktree() {
    let lab = lab();
    git::restore_worktree_to_snapshot(&lab.repo.main, "feature", &lab.session_id, None).unwrap();
    lab.end_by_quit();
    // What the user did after the quit.
    write(&lab.repo.main, "keep.txt", "changed again\n");

    let moved = recover_interrupted_integrations(&lab.store);

    assert_eq!(moved, std::slice::from_ref(&lab.session_id));
    assert_eq!(read(&lab.repo.main, "keep.txt"), "changed again\n");
    assert_eq!(
        lab.row().independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
}

/// A row an app quit left `queued` in the integrating phase is one nothing
/// can start: the drain hands a waiting session to the integration, and a
/// resume refuses this one. It goes back to the waiting phase.
#[test]
fn the_launch_pass_unsticks_a_row_queued_in_the_integrating_phase() {
    let lab = lab();
    lab.end_by_quit();
    assert!(lab
        .store
        .transition_app_quit_to_queued(&lab.session_id)
        .unwrap());
    assert_eq!(lab.row().status, SessionStatus::Queued);
    assert_eq!(
        lab.row().independent_phase,
        Some(IndependentPhase::Integrating)
    );

    let moved = recover_interrupted_integrations(&lab.store);

    assert_eq!(moved, std::slice::from_ref(&lab.session_id));
    lab.assert_main_restored();
    let row = lab.row();
    assert_eq!(row.status, SessionStatus::Queued);
    assert_eq!(
        row.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
}

/// A row a Stop or a failure left in the integrating phase was settled by
/// its run. If that run could not put the worktree back, only the Retry
/// the user asks for tries again: the launch does not reset a branch on
/// its own for a row that no quit interrupted.
#[test]
fn the_launch_pass_leaves_a_stopped_or_failed_integration_alone() {
    for (status, reason) in [
        (SessionStatus::Cancelled, CompletionReason::Interrupted),
        (SessionStatus::Error, CompletionReason::TurnComplete),
    ] {
        let lab = lab();
        assert!(lab
            .store
            .transition_from_running(&lab.session_id, status, None, Some(&reason))
            .unwrap());

        assert!(recover_interrupted_integrations(&lab.store).is_empty());

        lab.assert_main_mid_cherry_pick();
        assert!(lab.pinned());
        assert_eq!(
            lab.row().independent_phase,
            Some(IndependentPhase::Integrating)
        );
    }
}

/// The pass's rows do not hold the branch's worktree. Where another
/// session is at work in it, started by another Staged instance since the
/// quit, a reset would take that session's work: the snapshot stays pinned
/// for this session's next attempt, which restores while it holds the
/// worktree.
#[test]
fn the_launch_pass_leaves_a_worktree_another_session_is_working_in() {
    let lab = lab();
    lab.end_by_quit();
    let other =
        Session::new_running("serial", Path::new(&lab.repo.main)).with_branch(&lab.branch.id);
    lab.store.create_session(&other).unwrap();

    let moved = recover_interrupted_integrations(&lab.store);

    assert_eq!(moved, std::slice::from_ref(&lab.session_id));
    lab.assert_main_mid_cherry_pick();
    assert!(lab.pinned());
    assert_eq!(
        lab.row().independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
}

/// A session implementing in its own side worktree is not in the branch's
/// worktree, and does not hold the restore up.
#[test]
fn the_launch_pass_restores_beside_a_running_implementation() {
    let lab = lab();
    lab.end_by_quit();
    let implementing = Session::new_running("parallel", lab.repo.root())
        .as_independent()
        .with_branch(&lab.branch.id);
    lab.store.create_session(&implementing).unwrap();

    recover_interrupted_integrations(&lab.store);

    lab.assert_main_restored();
}

// ---------------------------------------------------------------------------
// Where these are called
// ---------------------------------------------------------------------------

/// At launch: after the dead-owner recovery, which ends the rows a crash
/// left `running`, and before anything that starts a session: the launch
/// resume's detection, the deferred pushes and the kick of every branch
/// with queued rows.
#[test]
fn the_launch_pass_runs_after_dead_owner_recovery_and_before_any_queue_is_kicked() {
    let lib = include_str!("../../../lib.rs");
    let at = |needle: &str| lib.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let dead_owners =
        at("session_runner::recover_dead_sessions(Arc::clone(&store), app.handle().clone());");
    let pass = at("session_runner::integration::recover_interrupted_integrations(&store);");
    let launch_resume = at("launch_resume::detect_at_launch(app.handle(), &store);");
    let deferred_pushes =
        at("launch_resume::kick_deferred_pushes_at_launch(app.handle(), &store);");
    let kick = at("session_queue::kick_all_with_queued_work(");

    assert!(dead_owners < pass);
    assert!(pass < launch_resume && pass < deferred_pushes && pass < kick);
    // On the launch's own thread, not on the task the kick runs on: the
    // kick cannot come first.
    let spawned = at("tauri::async_runtime::spawn_blocking(move || {\n                if let Some(store) = &transfer_store {");
    assert!(pass < spawned && spawned < kick);
}

/// In the dead-owner recovery: the worktree is put back before the row is
/// ended, and the row is in the waiting phase before its branch is kicked.
#[test]
fn dead_owner_recovery_restores_before_it_ends_the_row_or_kicks_the_branch() {
    let source = include_str!("../../../session_runner.rs");
    let body = &source[source
        .find("\nfn recover_dead_session<R: tauri::Runtime>(")
        .expect("recover_dead_session")..];
    let body = &body[..body.find("\n}\n").expect("end of function")];
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let restore = at("integration::restore_before_ending(store, session);");
    let ended = at(".transition_from_running(");
    let waits = at("integration::wait_for_branch_again(store, &session.id);");
    let kick = at("crate::session_queue::kick(");
    assert!(restore < ended && ended < waits && waits < kick);
}
