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
    /// The branch's tip then.
    tip: String,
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
    let tip = repo.land_a_conflicting_commit();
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
        tip,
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

    /// The row as a quit leaves it when the run settled inside the quit's
    /// budget: ended as `app_quit`, in the integrating phase.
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

    /// What the run's own restore leaves when it cannot be done, say on a
    /// locked index: the snapshot still pinned, with the commit the branch
    /// was at when the restore gave up.
    fn the_runs_restore_gave_up(&self) {
        let namespace = git::integration_snapshot_namespace(&self.session_id).unwrap();
        let left_at = self.main_head();
        try_git(
            &self.repo.main,
            &["update-ref", &format!("{namespace}left-at"), &left_at],
        )
        .unwrap();
        assert_eq!(
            git::pinned_integration_snapshot(&self.repo.main, &self.session_id)
                .unwrap()
                .unwrap()
                .left_at,
            Some(left_at)
        );
    }

    fn main_head(&self) -> String {
        git::get_head_sha(&self.repo.main).unwrap()
    }

    /// The branch's worktree is as the turn found it: the tip, the user's
    /// change, the file that was untracked, and no cherry-pick. The file
    /// the turn left untracked is gone: the snapshot lists the ones that
    /// were there before it.
    fn assert_main_restored(&self) {
        assert_eq!(git::operation_in_progress(&self.repo.main).unwrap(), None);
        assert_eq!(read(&self.repo.main, "keep.txt"), "the user's own change\n");
        assert_eq!(read(&self.repo.main, "untracked-before.txt"), "was here\n");
        assert!(!self.repo.main.join("made-by-the-turn.txt").exists());
        assert_eq!(State::of(&self.repo.main), self.before);
    }

    /// The turn left commits on the branch and nothing else: the pick
    /// that stopped was given up with the commit before it kept, and the
    /// file the turn made is gone. Nothing uncommitted is in the worktree
    /// that the snapshot does not hold.
    fn the_turn_left_only_commits(&self) {
        try_git(&self.repo.main, &["cherry-pick", "--skip"]).unwrap();
        std::fs::remove_file(self.repo.main.join("made-by-the-turn.txt")).unwrap();
        assert_eq!(git::operation_in_progress(&self.repo.main).unwrap(), None);
        assert_ne!(self.main_head(), self.tip);
    }

    /// The commits the session has kept under refs of its own.
    fn kept(&self) -> Vec<String> {
        git::list_kept_changes(&self.repo.main, &self.session_id).unwrap()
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
    // What the turn left in the worktree may not all have been the
    // turn's: the stopped pick and the new file are in a commit, and the
    // row says which and how to get them back.
    let [kept] = lab.kept().try_into().expect("one kept commit");
    let text = row.error_message.expect("where the work went");
    assert!(
        text.contains(&format!("kept in the commit {kept}")),
        "{text}"
    );
    assert!(text.contains("made-by-the-turn.txt"), "{text}");
    assert_eq!(
        try_git(
            &lab.repo.main,
            &["show", &format!("{kept}^3:made-by-the-turn.txt")]
        )
        .unwrap(),
        "untracked\n"
    );
    assert!(
        try_git(&lab.repo.main, &["show", &format!("{kept}:shared.txt")])
            .unwrap()
            .contains("<<<<<<<"),
        "the conflict as it stood"
    );
    let commit = lab
        .store
        .get_commit_by_session(&lab.session_id)
        .unwrap()
        .unwrap();
    assert_eq!(commit.sha, None, "never recorded as landed");
    // The side worktree still has what the next attempt lands.
    assert!(lab.repo.side.join("feature.txt").is_file());
}

/// The resume at launch puts the recovered row back on the queue, which
/// clears the text the recovery just wrote, before anyone need have read
/// it. Where the work went is in the session's transcript by then, and
/// what it says to run works over the worktree the recovery left.
#[test]
fn where_a_dead_owners_work_went_stays_in_the_transcript_after_the_launch_requeues_it() {
    let lab = lab();
    let app = tauri::test::mock_app();
    crate::session_runner::recover_dead_sessions_with(
        Arc::clone(&lab.store),
        app.handle().clone(),
        |_, _, _| false,
    );
    let [kept] = lab.kept().try_into().expect("one kept commit");
    assert!(lab.row().error_message.is_some());

    // The launch's resume.
    assert!(lab
        .store
        .requeue_independent_session_for_integration(&lab.session_id)
        .unwrap());

    assert_eq!(lab.row().error_message, None, "the row says nothing now");
    let notes: Vec<String> = lab
        .store
        .get_session_messages(&lab.session_id)
        .unwrap()
        .into_iter()
        .filter(|message| {
            message.acp.acp_event_kind.as_deref()
                == Some(crate::agent::writer::KEPT_WORK_NOTE_EVENT)
        })
        .map(|message| message.content)
        .collect();
    let [note] = notes.try_into().expect("one note");
    assert!(
        note.contains(&format!("kept in the commit {kept}")),
        "{note}"
    );
    assert!(note.contains("made-by-the-turn.txt"), "{note}");
    // The snapshot had a change of the user's to a tracked file, which is
    // what an apply of the whole commit stops on.
    super::super::tests::run_as_printed(&lab.repo.main, &note);
    assert_eq!(read(&lab.repo.main, "made-by-the-turn.txt"), "untracked\n");
    assert!(read(&lab.repo.main, "shared.txt").contains("<<<<<<<"));
    assert_eq!(read(&lab.repo.main, "keep.txt"), "the user's own change\n");
}

/// An agent's `git add -A` stages the files that were untracked in the
/// branch's worktree before its turn. After a crash all that is left of
/// the turn is the snapshot's refs, and they say which files those were:
/// the reset does not take the user's file off the disk with the index
/// entry the agent gave it, and the file the turn made is removed.
#[test]
fn a_dead_owners_integration_keeps_a_file_that_was_untracked_before_the_turn() {
    let lab = lab();
    try_git(&lab.repo.main, &["add", "-A"]).unwrap();
    assert!(git::list_uncommitted_paths(&lab.repo.main)
        .unwrap()
        .untracked
        .is_empty());
    let app = tauri::test::mock_app();

    crate::session_runner::recover_dead_sessions_with(
        Arc::clone(&lab.store),
        app.handle().clone(),
        |_, _, _| false,
    );

    assert_eq!(
        read(&lab.repo.main, "untracked-before.txt"),
        "was here\n",
        "the user's file"
    );
    lab.assert_main_restored();
    assert!(!lab.pinned());
}

/// The restore comes while the row is still `running`, which is what
/// keeps the branch's queue from starting anything in the worktree.
#[test]
fn the_restore_of_a_dead_owners_integration_holds_the_row_running() {
    let lab = lab();

    let held = restore_before_ending(&lab.store, &lab.row()).expect("an integration");

    assert!(
        matches!(
            &held.recovered,
            Recovered::Restored { set_aside: Some(text) } if text.contains("kept in the commit")
        ),
        "{:?}",
        held.recovered
    );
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

/// A run that settled inside the quit's budget, and could not put the
/// worktree back, leaves the row ended as `app_quit` in the integrating
/// phase, with the turn's commits on the branch and the snapshot pinned
/// with where the branch was left. Nothing has landed since and nothing
/// uncommitted is there but the snapshot's own, so the launch pass puts
/// the worktree back, and returns the session to the waiting phase, where
/// the launch resume re-queues it. The commits it took off the branch are
/// under a ref.
#[test]
fn the_launch_pass_restores_an_integration_a_quit_left_unsettled() {
    let lab = lab();
    lab.the_turn_left_only_commits();
    let left_at = lab.main_head();
    lab.the_runs_restore_gave_up();
    lab.end_by_quit();

    let moved = recover_interrupted_integrations(&lab.store);

    assert_eq!(moved, std::slice::from_ref(&lab.session_id));
    lab.assert_main_restored();
    assert_eq!(lab.kept(), [left_at]);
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
    git::restore_worktree_to_snapshot(
        &lab.repo.main,
        "feature",
        &lab.session_id,
        SinceSnapshot::Held,
    )
    .unwrap();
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
    lab.the_turn_left_only_commits();
    lab.the_runs_restore_gave_up();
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

/// The rows of the launch pass ended some time ago, and the branch's
/// queue went on without them. Where other sessions have landed since,
/// `HEAD` descends from the snapshot's tip and every commit past it is
/// theirs: the pass resets nothing, and the session waits for the branch
/// with its snapshot still pinned, for its next attempt to look at.
#[test]
fn the_launch_pass_leaves_a_branch_others_have_landed_on_since() {
    let lab = lab();
    lab.the_runs_restore_gave_up();
    lab.end_by_quit();
    // The pick was ended by hand, and two sessions landed.
    try_git(&lab.repo.main, &["cherry-pick", "--abort"]).unwrap();
    lab.repo.commit_file(
        &lab.repo.main,
        "landed-1.txt",
        "one\n",
        "feat: landed since, 1",
    );
    let landed = lab.repo.commit_file(
        &lab.repo.main,
        "landed-2.txt",
        "two\n",
        "feat: landed since, 2",
    );
    let before = State::of(&lab.repo.main);

    let moved = recover_interrupted_integrations(&lab.store);

    assert_eq!(moved, std::slice::from_ref(&lab.session_id));
    assert_eq!(
        lab.main_head(),
        landed,
        "what landed is still on the branch"
    );
    assert_eq!(State::of(&lab.repo.main), before, "nothing was touched");
    assert!(lab.pinned());
    assert_eq!(
        lab.row().independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
}

/// With no record of where the attempt left the branch, the one commit
/// the pass can vouch for is the snapshot's tip. A branch that is past it
/// is left alone: the commits may be the turn's, and may be someone's who
/// landed after it.
#[test]
fn the_launch_pass_does_not_reset_a_branch_it_cannot_prove_is_the_attempts() {
    let lab = lab();
    lab.end_by_quit();
    let head = lab.main_head();

    let moved = recover_interrupted_integrations(&lab.store);

    assert_eq!(moved, std::slice::from_ref(&lab.session_id));
    assert_eq!(lab.main_head(), head);
    lab.assert_main_mid_cherry_pick();
    assert!(lab.pinned());
}

/// A session implementing in its own side worktree is not in the branch's
/// worktree, and does not hold the restore up.
#[test]
fn the_launch_pass_restores_beside_a_running_implementation() {
    let lab = lab();
    lab.the_turn_left_only_commits();
    lab.the_runs_restore_gave_up();
    lab.end_by_quit();
    let implementing = Session::new_running("parallel", lab.repo.root())
        .as_independent()
        .with_branch(&lab.branch.id);
    lab.store.create_session(&implementing).unwrap();

    recover_interrupted_integrations(&lab.store);

    lab.assert_main_restored();
}

/// The quit left the worktree in the middle of the pick, with a file
/// beside it that git does not track. Ending the pick and resetting would
/// take both out of the worktree, and nothing says they are the turn's
/// and not what someone did there since. The pass has no row to say on
/// where a commit of them is, so it changes nothing, the index and the
/// pick included, and leaves the restore to the session's next attempt.
#[test]
fn the_launch_pass_leaves_a_stopped_pick_exactly_as_it_is() {
    let lab = lab();
    // The agent had swept the user's untracked file into the index, which
    // is what a restore takes back out before anything else.
    try_git(&lab.repo.main, &["add", "untracked-before.txt"]).unwrap();
    lab.the_runs_restore_gave_up();
    lab.end_by_quit();
    let before = State::of(&lab.repo.main);

    let moved = recover_interrupted_integrations(&lab.store);

    assert_eq!(moved, std::slice::from_ref(&lab.session_id));
    assert_eq!(State::of(&lab.repo.main), before, "nothing was touched");
    lab.assert_main_mid_cherry_pick();
    assert!(lab.pinned(), "the restore is still owed");
    assert_eq!(lab.kept(), [""; 0]);
    assert_eq!(
        lab.row().independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
}

/// Between the quit and this launch the user went on working in the
/// branch's worktree: the stopped pick given up by hand, with the commit
/// it had made left on the branch, and an edit of their own. The branch
/// has not moved, so nothing says the worktree is not the attempt's, and
/// the reset the pass would make discards that edit. The pass has no row
/// to say on where a reset put it, so it resets nothing and leaves the
/// restore to the session's next attempt.
#[test]
fn the_launch_pass_leaves_work_done_in_the_worktree_since_the_quit() {
    let lab = lab();
    lab.the_runs_restore_gave_up();
    lab.end_by_quit();
    let left_at = lab.main_head();
    try_git(&lab.repo.main, &["cherry-pick", "--quit"]).unwrap();
    try_git(&lab.repo.main, &["reset", "-q", "--hard", "HEAD"]).unwrap();
    assert_eq!(lab.main_head(), left_at, "the branch has not moved");
    write(
        &lab.repo.main,
        "other.txt",
        "edited while Staged was closed\n",
    );
    let before = State::of(&lab.repo.main);

    let moved = recover_interrupted_integrations(&lab.store);

    assert_eq!(moved, std::slice::from_ref(&lab.session_id));
    assert_eq!(State::of(&lab.repo.main), before, "nothing was touched");
    assert!(lab.pinned(), "the restore is still owed");
    assert_eq!(
        lab.row().independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(lab.kept(), [""; 0]);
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
