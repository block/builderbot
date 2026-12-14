//! The repo-session cancel, state by state, on an in-memory store behind a
//! mock app: what a queued, running, starting, paused and ended session
//! each come to, and what the tools read to know their project session was
//! stopped.
//!
//! [`Fixture`] is shared with `session_commands::stop_children`'s tests,
//! which run the same cancel for every child of a stopped session.

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tauri::{Listener, Manager};

use super::*;
use crate::session_queue::kick::BranchQueueKicker;
use crate::session_queue::KickSource;
use crate::session_runner::ExternalSessionRegistration;
use crate::store::{
    Branch, Commit, IndependentPhase, Note, Project, ProjectRepo, Review, ReviewScope, Session,
};

/// A project with one repo and its branch, a project session running in
/// it, and what a cancel reaches: the registry, the branch queue's kicker
/// (which records its kicks and drains nothing) and the status events.
pub(crate) struct Fixture {
    pub(crate) store: Arc<Store>,
    pub(crate) registry: Arc<SessionRegistry>,
    pub(crate) kicker: Arc<BranchQueueKicker>,
    pub(crate) app: tauri::App<tauri::test::MockRuntime>,
    pub(crate) project: Project,
    pub(crate) branch: Branch,
    /// The project session the repo sessions below belong to, `running`.
    pub(crate) parent: Session,
    events: Arc<Mutex<Vec<Value>>>,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let store = Arc::new(Store::in_memory().unwrap());
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let repo = ProjectRepo::new(&project.id, "test-owner/test-repo", "main", None);
        store.create_project_repo(&repo).unwrap();
        let branch = Branch::new(&project.id, "feature", "main").with_project_repo(&repo.id);
        store.create_branch(&branch).unwrap();

        let kicker = Arc::new(BranchQueueKicker::recording());
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("failed to build mock app");
        app.manage(Arc::clone(&kicker));
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        app.handle()
            .listen_any("session-status-changed", move |event| {
                seen.lock()
                    .unwrap()
                    .push(serde_json::from_str(event.payload()).unwrap());
            });

        let parent = Session::new_running("project session", Path::new("/tmp"));
        store.create_session(&parent).unwrap();
        Self {
            store,
            registry: Arc::new(SessionRegistry::new()),
            kicker,
            app,
            project,
            branch,
            parent,
            events,
        }
    }

    /// Another project session in the same project, `running`.
    pub(crate) fn another_parent(&self) -> Session {
        let parent = Session::new_running("another project session", Path::new("/tmp"));
        self.store.create_session(&parent).unwrap();
        parent
    }

    /// A repo session as `start_repo_session` leaves it: `queued` on the
    /// branch for `parent_id`, with the stub of the `kind` of artifact it
    /// is to make (`"commit"`, `"note"` or `"review"`).
    pub(crate) fn queued_child(&self, parent_id: &str, kind: &str) -> Session {
        let session = Session::new_queued(kind)
            .with_branch(&self.branch.id)
            .with_parent_session(parent_id);
        self.store.create_session(&session).unwrap();
        self.give_artifact(&session.id, kind);
        session
    }

    fn give_artifact(&self, session_id: &str, kind: &str) {
        let branch_id = &self.branch.id;
        match kind {
            "commit" => self
                .store
                .create_commit(&Commit::new_pending(branch_id).with_session(session_id))
                .unwrap(),
            "note" => self
                .store
                .create_note(&Note::new(branch_id, "research", "").with_session(session_id))
                .unwrap(),
            "review" => self
                .store
                .create_review(
                    &Review::new(branch_id, "", ReviewScope::Branch).with_session(session_id),
                )
                .unwrap(),
            other => panic!("unknown artifact kind {other}"),
        }
    }

    /// A repo session the queue has claimed, `running` in the store, whose
    /// start has not registered it yet.
    pub(crate) fn starting_child(&self, parent_id: &str, kind: &str) -> Session {
        let session = self.queued_child(parent_id, kind);
        self.store
            .transition_queued_to_running(&session.id)
            .unwrap();
        session
    }

    /// A repo session with a turn under way: `running` in the store and
    /// registered. The registration is the turn's, and has to be kept for
    /// as long as the turn is to be there.
    pub(crate) fn running_child(
        &self,
        parent_id: &str,
        kind: &str,
    ) -> (Session, ExternalSessionRegistration) {
        let session = self.starting_child(parent_id, kind);
        let registration = self.registry.register_external(&session.id);
        (session, registration)
    }

    /// A repo session parked on a provider limit for an automatic resume.
    pub(crate) fn paused_child(&self, parent_id: &str, kind: &str) -> Session {
        let session = self.starting_child(parent_id, kind);
        assert!(self
            .store
            .transition_running_to_rate_limited(&session.id, Some("rate limit"), None, None)
            .unwrap());
        session
    }

    /// An independent commit session that has implemented and is back on
    /// the branch's queue, waiting to land its commits.
    pub(crate) fn child_awaiting_integration(&self, parent_id: &str) -> Session {
        let session = Session::new_queued("independent commit")
            .with_branch(&self.branch.id)
            .with_parent_session(parent_id)
            .as_independent();
        self.store.create_session(&session).unwrap();
        self.give_artifact(&session.id, "commit");
        self.store
            .transition_queued_to_running(&session.id)
            .unwrap();
        assert!(self
            .store
            .park_independent_session_for_integration(&session.id)
            .unwrap());
        session
    }

    /// A repo session that ran and ended as `status`.
    pub(crate) fn ended_child(
        &self,
        parent_id: &str,
        kind: &str,
        status: SessionStatus,
        reason: CompletionReason,
    ) -> Session {
        let session = self.starting_child(parent_id, kind);
        let error = (status == SessionStatus::Error).then_some("it failed");
        assert!(self
            .store
            .transition_from_running(&session.id, status, error, Some(&reason))
            .unwrap());
        session
    }

    pub(crate) fn row(&self, session_id: &str) -> Session {
        self.store.get_session(session_id).unwrap().unwrap()
    }

    /// The row as a client would read it, for comparing a row with itself.
    pub(crate) fn row_json(&self, session_id: &str) -> Value {
        serde_json::to_value(self.row(session_id)).unwrap()
    }

    /// Require that `session_id` ended as a cancel on its project
    /// session's account ends one.
    #[track_caller]
    pub(crate) fn assert_cancelled(&self, session_id: &str) {
        let row = self.row(session_id);
        assert_eq!(row.status, SessionStatus::Cancelled, "{}", row.prompt);
        assert_eq!(
            row.completion_reason,
            Some(CompletionReason::ProjectSessionInterrupted),
            "{}",
            row.prompt
        );
    }

    /// Require that the registered turn of `session_id` was told to stop,
    /// for its runner to record as a cancel on its project session's
    /// account.
    #[track_caller]
    pub(crate) fn assert_turn_cancelled(
        &self,
        session_id: &str,
        registration: &ExternalSessionRegistration,
    ) {
        assert!(registration.token().is_cancelled());
        assert_eq!(
            self.registry.cancellation_completion_reason(session_id),
            Some(CompletionReason::ProjectSessionInterrupted)
        );
    }

    /// The status events sent for `session_id` so far.
    pub(crate) fn events_for(&self, session_id: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["sessionId"] == session_id)
            .cloned()
            .collect()
    }

    fn cancel(&self, session_id: &str) {
        cancel_repo_session(&self.store, &self.registry, self.app.handle(), session_id).unwrap();
    }
}

/// A queued session is cancelled where it waits. Clients are told, with the
/// project the row is in, and the branch is kicked so that what was queued
/// behind it can start.
#[test]
fn a_queued_session_is_cancelled_and_its_branch_moves_on() {
    let f = Fixture::new();
    let queued = f.queued_child(&f.parent.id, "commit");

    f.cancel(&queued.id);

    f.assert_cancelled(&queued.id);
    let events = f.events_for(&queued.id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["status"], "cancelled");
    assert_eq!(events[0]["completionReason"], "project_session_interrupted");
    assert_eq!(events[0]["branchId"], f.branch.id.as_str());
    assert_eq!(events[0]["projectId"], f.project.id.as_str());
    assert_eq!(
        f.kicker.kicked(),
        vec![(f.branch.id.clone(), KickSource::Mcp)]
    );
    // The stub it was started with stays with the row.
    assert!(f.store.get_commit_by_session(&queued.id).unwrap().is_some());
}

/// An independent commit session that has implemented waits on the queue
/// again to land its commits. It is cancelled there like any queued row,
/// and keeps the phase it was in, which says what did not finish.
#[test]
fn an_independent_session_waiting_to_land_is_cancelled_in_its_phase() {
    let f = Fixture::new();
    let waiting = f.child_awaiting_integration(&f.parent.id);
    assert_eq!(f.row(&waiting.id).status, SessionStatus::Queued);

    f.cancel(&waiting.id);

    f.assert_cancelled(&waiting.id);
    assert_eq!(
        f.row(&waiting.id).independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(
        f.kicker.kicked(),
        vec![(f.branch.id.clone(), KickSource::Mcp)]
    );
}

/// A running session's turn is told to stop, with the reason its runner is
/// to record. The row is the runner's to end, as for any Stop of a
/// registered turn.
#[test]
fn a_running_session_has_its_turn_cancelled() {
    let f = Fixture::new();
    let (running, registration) = f.running_child(&f.parent.id, "note");

    f.cancel(&running.id);

    f.assert_turn_cancelled(&running.id, &registration);
    assert_eq!(f.row(&running.id).status, SessionStatus::Running);
}

/// A session the queue has just claimed is `running` in the store before
/// its start registers it. The cancel is kept for the registration, which
/// starts the turn already cancelled.
#[test]
fn a_session_that_is_starting_is_cancelled_when_it_registers() {
    let f = Fixture::new();
    let starting = f.starting_child(&f.parent.id, "review");

    f.cancel(&starting.id);

    let registration = f.registry.register_external(&starting.id);
    f.assert_turn_cancelled(&starting.id, &registration);
}

/// A paused session, parked on a provider limit or a network failure, has
/// no runner, so neither the queued transition nor the registry can cancel
/// it: the store write is the whole cancel. The tool once fell through
/// here, reported `paused`, and left the scheduler to restart the session.
#[test]
fn a_paused_session_is_cancelled_through_the_store() {
    let f = Fixture::new();
    let paused = f.paused_child(&f.parent.id, "commit");
    assert_eq!(f.store.get_rate_limited_paused_sessions().unwrap().len(), 1);

    f.cancel(&paused.id);

    f.assert_cancelled(&paused.id);
    // The scheduler neither lists the row nor wins its claim.
    assert!(f
        .store
        .get_rate_limited_paused_sessions()
        .unwrap()
        .is_empty());
    assert!(!f
        .store
        .transition_to_running_with_provider_metadata(&paused.id, None)
        .unwrap());
    let events = f.events_for(&paused.id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["completionReason"], "project_session_interrupted");
    assert_eq!(
        f.kicker.kicked(),
        vec![(f.branch.id.clone(), KickSource::Mcp)]
    );
}

/// A session that has ended is left as it ended: its row is not written,
/// nothing is announced, and the branch is not kicked. No cancel is left
/// behind for a later turn of it to start with, either.
#[test]
fn a_session_that_has_ended_is_left_as_it_ended() {
    let f = Fixture::new();
    for (status, reason) in [
        (SessionStatus::Completed, CompletionReason::TurnComplete),
        (SessionStatus::Error, CompletionReason::Unknown),
        (SessionStatus::Cancelled, CompletionReason::Interrupted),
    ] {
        let ended = f.ended_child(&f.parent.id, "note", status, reason);
        let before = f.row_json(&ended.id);

        f.cancel(&ended.id);

        assert_eq!(f.row_json(&ended.id), before);
        assert!(f.events_for(&ended.id).is_empty());
        let resumed = f.registry.register_external(&ended.id);
        assert!(!resumed.token().is_cancelled());
    }
    assert!(f.kicker.kicked().is_empty());
}

/// The tools ask whether their project session's turn was stopped by the
/// user, and only a user's Stop says yes: the registry records it as
/// `interrupted`. They ask the turn they were served for, so the answer
/// outlasts its registry entry: it is the same once the stopped turn has
/// deregistered, and once the session has been resumed and a new turn is
/// registered under its id, which has an answer of its own.
#[test]
fn a_users_stop_of_the_turn_is_read_after_its_entry_is_gone_and_replaced() {
    let registry = Arc::new(SessionRegistry::new());

    let turn = registry.register_external("parent");
    let stopped = turn.turn_cancellation();
    assert!(!parent_stop_requested(&stopped));
    assert!(registry.cancel("parent"));
    assert!(parent_stop_requested(&stopped));
    assert!(stopped.token().is_cancelled());

    // The stopped turn's runner deregisters after its terminal write. The
    // registry has nothing under the id; the turn's record still has the
    // Stop.
    drop(turn);
    assert_eq!(registry.cancellation_completion_reason("parent"), None);
    assert!(parent_stop_requested(&stopped));

    // The user resumes the session: a new turn under the same id, which
    // no one has stopped. A call the old turn made still reads the old
    // turn's Stop, and the new turn's calls read none.
    let resumed = registry.register_external("parent");
    let successor = resumed.turn_cancellation();
    assert!(parent_stop_requested(&stopped));
    assert!(!parent_stop_requested(&successor));
    assert!(!successor.token().is_cancelled());

    // A Stop of the new turn is the new turn's.
    assert!(registry.cancel("parent"));
    assert!(parent_stop_requested(&successor));
}

/// A turn that was never cancelled was not stopped, and a cancel that is
/// not the user's Stop does not count as one: a quit has a reason of its
/// own, and so has a cancel made on a project session's account, which is
/// never made of a project session. Each stays a no after the entry is
/// gone, too.
#[test]
fn a_turn_that_was_not_stopped_by_the_user_does_not_count_as_stopped() {
    let registry = Arc::new(SessionRegistry::new());

    let turn = registry.register_external("never-cancelled");
    let never_cancelled = turn.turn_cancellation();
    drop(turn);
    assert!(!parent_stop_requested(&never_cancelled));
    assert!(!never_cancelled.token().is_cancelled());

    for other in [
        CompletionReason::AppQuit,
        CompletionReason::ProjectSessionInterrupted,
    ] {
        let turn = registry.register_external("other");
        let cancelled = turn.turn_cancellation();
        assert!(registry.cancel_with_completion_reason("other", other));
        assert!(cancelled.token().is_cancelled());
        assert!(!parent_stop_requested(&cancelled));
        drop(turn);
        assert!(!parent_stop_requested(&cancelled));
    }
}
