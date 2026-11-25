//! Tests for the independent commit session phase transitions: what each
//! write moves, what it leaves alone, and which rows it refuses.

use std::path::Path;

use rusqlite::params;

use super::models::*;
use super::Store;

const BASE: &str = "1111111111111111111111111111111111111111";
const NEW_BASE: &str = "2222222222222222222222222222222222222222";

struct Fixture {
    store: Store,
    branch: Branch,
}

fn fixture() -> Fixture {
    let store = Store::in_memory().unwrap();
    let project = Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    Fixture { store, branch }
}

impl Fixture {
    fn session(&self, id: &str) -> Session {
        self.store.get_session(id).unwrap().unwrap()
    }

    /// Backdate a row, so a later restamp of `updated_at` is visible and an
    /// untouched `created_at` is distinguishable from "now".
    fn backdate(&self, id: &str) {
        self.store
            .hold_connection()
            .execute(
                "UPDATE sessions SET created_at = 1000, updated_at = 2000 WHERE id = ?1",
                params![id],
            )
            .unwrap();
    }

    /// An independent session whose implementation turn is running in its
    /// side worktree, with an agent conversation and a recorded base.
    fn implementing(&self) -> Session {
        let session = Session::new_running("work", Path::new("/tmp/side"))
            .with_branch(&self.branch.id)
            .with_agent("agent-1")
            .as_independent();
        self.store.create_session(&session).unwrap();
        assert!(self
            .store
            .set_session_independent_base_sha(&session.id, BASE)
            .unwrap());
        self.backdate(&session.id);
        session
    }

    /// One whose implementation ended with commits: queued, waiting for the
    /// branch's exclusive slot.
    fn awaiting_integration(&self) -> Session {
        let session = self.implementing();
        assert!(self
            .store
            .park_independent_session_for_integration(&session.id)
            .unwrap());
        self.backdate(&session.id);
        session
    }

    /// One that holds the branch's exclusive slot and is integrating.
    fn integrating(&self) -> Session {
        let session = self.awaiting_integration();
        assert!(self
            .store
            .claim_independent_session_for_integration(&session.id)
            .unwrap());
        self.backdate(&session.id);
        session
    }

    /// One whose commits have landed and whose row has completed.
    fn integrated(&self) -> Session {
        let session = self.integrating();
        assert!(self
            .store
            .mark_independent_session_integrated(&session.id)
            .unwrap());
        assert!(self
            .store
            .transition_from_running(
                &session.id,
                SessionStatus::Completed,
                None,
                Some(&CompletionReason::TurnComplete),
            )
            .unwrap());
        self.backdate(&session.id);
        session
    }

    /// An ordinary serial commit session, running.
    fn serial_running(&self) -> Session {
        let session = Session::new_running("work", Path::new("/tmp/main"))
            .with_branch(&self.branch.id)
            .with_agent("agent-1");
        self.store.create_session(&session).unwrap();
        session
    }

    fn end(&self, id: &str, status: SessionStatus, reason: CompletionReason) {
        assert!(self
            .store
            .transition_from_running(id, status, Some("ended"), Some(&reason))
            .unwrap());
    }
}

#[test]
fn phase_strings_round_trip_and_match_the_serialized_form() {
    for phase in [
        IndependentPhase::Implementing,
        IndependentPhase::AwaitingIntegration,
        IndependentPhase::Integrating,
        IndependentPhase::Integrated,
    ] {
        assert_eq!(IndependentPhase::parse(phase.as_str()), Some(phase));
        // The column and the JSON the app receives use one spelling.
        assert_eq!(
            serde_json::to_value(phase).unwrap(),
            serde_json::Value::String(phase.as_str().to_string())
        );
    }
    assert_eq!(IndependentPhase::parse("landed"), None);
    assert_eq!(IndependentPhase::parse(""), None);
}

#[test]
fn a_serial_session_stores_and_serializes_no_phase() {
    let f = fixture();
    let session = f.serial_running();

    let stored = f.session(&session.id);
    assert_eq!(stored.independent_phase, None);
    assert_eq!(stored.independent_base_sha, None);

    let json = serde_json::to_value(&stored).unwrap();
    assert!(json.get("independentPhase").is_none());
    assert!(json.get("independentBaseSha").is_none());
}

#[test]
fn an_independent_session_starts_implementing_with_no_base() {
    let f = fixture();
    let queued = Session::new_queued("work")
        .with_branch(&f.branch.id)
        .as_independent();
    f.store.create_session(&queued).unwrap();

    let stored = f.session(&queued.id);
    assert_eq!(stored.status, SessionStatus::Queued);
    assert_eq!(
        stored.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert_eq!(stored.independent_base_sha, None);

    let json = serde_json::to_value(&stored).unwrap();
    assert_eq!(json["independentPhase"], "implementing");
}

#[test]
fn an_unknown_stored_phase_reads_as_none() {
    let f = fixture();
    let session = f.implementing();
    f.store
        .hold_connection()
        .execute(
            "UPDATE sessions SET independent_phase = 'landed' WHERE id = ?1",
            params![session.id],
        )
        .unwrap();

    assert_eq!(f.session(&session.id).independent_phase, None);
}

#[test]
fn the_base_is_recorded_only_while_implementing_and_is_bookkeeping() {
    let f = fixture();
    let session = f.implementing();

    assert!(f
        .store
        .set_session_independent_base_sha(&session.id, NEW_BASE)
        .unwrap());
    let stored = f.session(&session.id);
    assert_eq!(stored.independent_base_sha.as_deref(), Some(NEW_BASE));
    assert_eq!(
        stored.updated_at, 2000,
        "bookkeeping leaves the stamp alone"
    );

    // Once the session has moved on, the range it will apply is fixed.
    let waiting = f.awaiting_integration();
    assert!(!f
        .store
        .set_session_independent_base_sha(&waiting.id, NEW_BASE)
        .unwrap());
    assert_eq!(
        f.session(&waiting.id).independent_base_sha.as_deref(),
        Some(BASE)
    );

    // A serial session never gains one.
    let serial = f.serial_running();
    assert!(!f
        .store
        .set_session_independent_base_sha(&serial.id, BASE)
        .unwrap());
    assert_eq!(f.session(&serial.id).independent_base_sha, None);

    assert!(!f
        .store
        .set_session_independent_base_sha("missing", BASE)
        .unwrap());
}

#[test]
fn park_moves_a_running_implementation_onto_the_queue_in_place() {
    let f = fixture();
    let session = f.implementing();
    f.store
        .set_session_pre_head_sha(&session.id, Some(BASE))
        .unwrap();

    assert!(f
        .store
        .park_independent_session_for_integration(&session.id)
        .unwrap());

    let parked = f.session(&session.id);
    assert_eq!(parked.status, SessionStatus::Queued);
    assert_eq!(
        parked.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(parked.owner_pid, None);
    assert_eq!(parked.completion_reason, None);
    assert_eq!(parked.error_message, None);
    assert_eq!(
        parked.created_at, 1000,
        "the drain's ordering key is untouched, so the row lands in start order"
    );
    assert!(parked.updated_at > 2000);
    // What the integration resumes and applies.
    assert_eq!(parked.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(parked.working_dir, "/tmp/side");
    assert_eq!(parked.independent_base_sha.as_deref(), Some(BASE));
    assert_eq!(parked.branch_id.as_deref(), Some(f.branch.id.as_str()));

    // The row is on the branch's queue, and no longer in its busy set.
    let queued = f
        .store
        .get_queued_sessions_for_branch(&f.branch.id)
        .unwrap();
    assert_eq!(
        queued.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec![session.id.as_str()]
    );
    assert!(f
        .store
        .get_busy_sessions_for_branch(&f.branch.id)
        .unwrap()
        .is_empty());

    // Parking twice is a no-op.
    assert!(!f
        .store
        .park_independent_session_for_integration(&session.id)
        .unwrap());
}

#[test]
fn park_keeps_start_order_among_queued_rows() {
    let f = fixture();
    // Started first, still implementing while a later serial session queues.
    let independent = f.implementing();
    let later = Session::new_queued("later").with_branch(&f.branch.id);
    f.store.create_session(&later).unwrap();

    assert!(f
        .store
        .park_independent_session_for_integration(&independent.id)
        .unwrap());

    let queued = f
        .store
        .get_queued_sessions_for_branch(&f.branch.id)
        .unwrap();
    assert_eq!(
        queued.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec![independent.id.as_str(), later.id.as_str()]
    );
}

#[test]
fn park_refuses_rows_that_are_not_a_running_implementation() {
    let f = fixture();

    // Stopped before the park landed: the Stop wins, and the phase stays.
    let stopped = f.implementing();
    f.end(
        &stopped.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    assert!(!f
        .store
        .park_independent_session_for_integration(&stopped.id)
        .unwrap());
    let stored = f.session(&stopped.id);
    assert_eq!(stored.status, SessionStatus::Cancelled);
    assert_eq!(
        stored.independent_phase,
        Some(IndependentPhase::Implementing)
    );

    // Still waiting for a parallel slot.
    let waiting = Session::new_queued("work")
        .with_branch(&f.branch.id)
        .as_independent();
    f.store.create_session(&waiting).unwrap();
    assert!(!f
        .store
        .park_independent_session_for_integration(&waiting.id)
        .unwrap());

    // Already integrating.
    let integrating = f.integrating();
    assert!(!f
        .store
        .park_independent_session_for_integration(&integrating.id)
        .unwrap());
    assert_eq!(f.session(&integrating.id).status, SessionStatus::Running);

    // A serial session is never parked.
    let serial = f.serial_running();
    assert!(!f
        .store
        .park_independent_session_for_integration(&serial.id)
        .unwrap());
    let stored = f.session(&serial.id);
    assert_eq!(stored.status, SessionStatus::Running);
    assert_eq!(stored.independent_phase, None);

    assert!(!f
        .store
        .park_independent_session_for_integration("missing")
        .unwrap());
}

#[test]
fn claim_moves_a_waiting_row_to_running_and_integrating_together() {
    let f = fixture();
    let session = f.awaiting_integration();
    f.store
        .merge_session_provider_metadata(&session.id, &serde_json::json!({ "stale": true }))
        .unwrap();
    f.backdate(&session.id);

    assert!(f
        .store
        .claim_independent_session_for_integration(&session.id)
        .unwrap());

    let claimed = f.session(&session.id);
    assert_eq!(claimed.status, SessionStatus::Running);
    assert_eq!(
        claimed.independent_phase,
        Some(IndependentPhase::Integrating)
    );
    assert_eq!(claimed.owner_pid, Some(std::process::id()));
    assert_eq!(
        claimed.provider_metadata, None,
        "a new turn starts without the last one's metadata"
    );
    assert_eq!(claimed.created_at, 1000);
    assert!(claimed.updated_at > 2000);
    assert_eq!(claimed.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(claimed.independent_base_sha.as_deref(), Some(BASE));

    // Only one claim wins.
    assert!(!f
        .store
        .claim_independent_session_for_integration(&session.id)
        .unwrap());
}

#[test]
fn claim_refuses_rows_that_are_not_waiting_to_integrate() {
    let f = fixture();

    // Queued, but still waiting to implement: the ordinary claim's row.
    let waiting = Session::new_queued("work")
        .with_branch(&f.branch.id)
        .as_independent();
    f.store.create_session(&waiting).unwrap();
    assert!(!f
        .store
        .claim_independent_session_for_integration(&waiting.id)
        .unwrap());
    assert_eq!(f.session(&waiting.id).status, SessionStatus::Queued);

    // Cancelled while it waited.
    let cancelled = f.awaiting_integration();
    assert!(f
        .store
        .transition_from_queued(
            &cancelled.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap());
    assert!(!f
        .store
        .claim_independent_session_for_integration(&cancelled.id)
        .unwrap());
    let stored = f.session(&cancelled.id);
    assert_eq!(stored.status, SessionStatus::Cancelled);
    assert_eq!(
        stored.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );

    // A queued serial session.
    let serial = Session::new_queued("work").with_branch(&f.branch.id);
    f.store.create_session(&serial).unwrap();
    assert!(!f
        .store
        .claim_independent_session_for_integration(&serial.id)
        .unwrap());
    assert_eq!(f.session(&serial.id).status, SessionStatus::Queued);
}

#[test]
fn mark_integrated_moves_only_the_phase_of_a_running_integration() {
    let f = fixture();
    let session = f.integrating();

    assert!(f
        .store
        .mark_independent_session_integrated(&session.id)
        .unwrap());

    let marked = f.session(&session.id);
    assert_eq!(marked.independent_phase, Some(IndependentPhase::Integrated));
    assert_eq!(
        marked.status,
        SessionStatus::Running,
        "the ordinary completion write finishes the row"
    );
    assert_eq!(marked.owner_pid, Some(std::process::id()));
    assert!(marked.updated_at > 2000);

    assert!(!f
        .store
        .mark_independent_session_integrated(&session.id)
        .unwrap());

    // The completion write leaves the phase where it is.
    assert!(f
        .store
        .transition_from_running(
            &session.id,
            SessionStatus::Completed,
            None,
            Some(&CompletionReason::TurnComplete),
        )
        .unwrap());
    let completed = f.session(&session.id);
    assert_eq!(completed.status, SessionStatus::Completed);
    assert_eq!(
        completed.independent_phase,
        Some(IndependentPhase::Integrated)
    );
}

#[test]
fn mark_integrated_refuses_an_integration_a_stop_ended_first() {
    let f = fixture();

    let stopped = f.integrating();
    f.end(
        &stopped.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    assert!(!f
        .store
        .mark_independent_session_integrated(&stopped.id)
        .unwrap());
    assert_eq!(
        f.session(&stopped.id).independent_phase,
        Some(IndependentPhase::Integrating),
        "a stopped session keeps the phase it was in"
    );

    // An implementation turn records nothing on the branch.
    let implementing = f.implementing();
    assert!(!f
        .store
        .mark_independent_session_integrated(&implementing.id)
        .unwrap());

    let serial = f.serial_running();
    assert!(!f
        .store
        .mark_independent_session_integrated(&serial.id)
        .unwrap());
    assert_eq!(f.session(&serial.id).independent_phase, None);
}

#[test]
fn return_to_awaiting_moves_only_the_phase_whatever_the_status() {
    let f = fixture();

    // A pause: the runner hands the phase back while it still owns the row.
    let running = f.integrating();
    assert!(f
        .store
        .return_independent_session_to_awaiting_integration(&running.id)
        .unwrap());
    let stored = f.session(&running.id);
    assert_eq!(
        stored.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(stored.status, SessionStatus::Running);
    assert_eq!(stored.owner_pid, Some(std::process::id()));
    assert!(stored.updated_at > 2000);
    assert_eq!(stored.independent_base_sha.as_deref(), Some(BASE));

    // A crash: dead-owner recovery has already ended the row.
    let crashed = f.integrating();
    f.end(&crashed.id, SessionStatus::Error, CompletionReason::AppQuit);
    assert!(f
        .store
        .return_independent_session_to_awaiting_integration(&crashed.id)
        .unwrap());
    let stored = f.session(&crashed.id);
    assert_eq!(
        stored.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(stored.status, SessionStatus::Error);
    assert_eq!(stored.completion_reason, Some(CompletionReason::AppQuit));
    // The launch resume then re-queues it like any row a quit ended.
    assert!(f.store.transition_app_quit_to_queued(&crashed.id).unwrap());
    let stored = f.session(&crashed.id);
    assert_eq!(stored.status, SessionStatus::Queued);
    assert_eq!(
        stored.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );

    // Already back.
    assert!(!f
        .store
        .return_independent_session_to_awaiting_integration(&running.id)
        .unwrap());
}

#[test]
fn return_to_awaiting_refuses_every_other_phase() {
    let f = fixture();

    let implementing = f.implementing();
    let integrated = f.integrated();
    let serial = f.serial_running();
    for (id, phase) in [
        (&implementing.id, Some(IndependentPhase::Implementing)),
        (&integrated.id, Some(IndependentPhase::Integrated)),
        (&serial.id, None),
    ] {
        assert!(!f
            .store
            .return_independent_session_to_awaiting_integration(id)
            .unwrap());
        assert_eq!(f.session(id).independent_phase, phase);
    }
}

#[test]
fn requeue_puts_a_stopped_failed_or_paused_integration_back_on_the_queue() {
    let f = fixture();

    // Stopped while integrating.
    let stopped = f.integrating();
    f.end(
        &stopped.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    // Failed while integrating.
    let failed = f.integrating();
    f.end(&failed.id, SessionStatus::Error, CompletionReason::Unknown);
    // Stopped while it waited for its turn.
    let stopped_waiting = f.awaiting_integration();
    assert!(f
        .store
        .transition_from_queued(
            &stopped_waiting.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap());
    // Paused mid-integration: phase handed back, then the status paused.
    let paused = f.integrating();
    assert!(f
        .store
        .return_independent_session_to_awaiting_integration(&paused.id)
        .unwrap());
    assert!(f
        .store
        .transition_running_to_rate_limited(
            &paused.id,
            Some("limit"),
            Some("2026-01-01T00:00:00Z"),
            None,
        )
        .unwrap());

    for id in [&stopped.id, &failed.id, &stopped_waiting.id, &paused.id] {
        f.backdate(id);
        assert!(
            f.store
                .requeue_independent_session_for_integration(id)
                .unwrap(),
            "{:?}",
            f.session(id)
        );

        let requeued = f.session(id);
        assert_eq!(requeued.status, SessionStatus::Queued);
        assert_eq!(
            requeued.independent_phase,
            Some(IndependentPhase::AwaitingIntegration)
        );
        assert_eq!(requeued.owner_pid, None);
        assert_eq!(requeued.error_message, None);
        assert_eq!(requeued.completion_reason, None);
        assert_eq!(requeued.rate_limit_resets_at, None);
        assert_eq!(requeued.created_at, 1000, "the row keeps its place");
        assert!(requeued.updated_at > 2000);
        assert_eq!(requeued.agent_id.as_deref(), Some("agent-1"));
        assert_eq!(requeued.independent_base_sha.as_deref(), Some(BASE));

        // And the queue can claim it again.
        assert!(f
            .store
            .claim_independent_session_for_integration(id)
            .unwrap());
    }
}

#[test]
fn requeue_refuses_rows_with_no_integration_to_retry() {
    let f = fixture();

    // Stopped while implementing: Continue resumes it in place instead.
    let stopped_implementing = f.implementing();
    f.end(
        &stopped_implementing.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    // Live rows: already queued, and already integrating.
    let waiting = f.awaiting_integration();
    let integrating = f.integrating();
    // Landed.
    let integrated = f.integrated();
    // A stopped serial session.
    let serial = f.serial_running();
    f.end(
        &serial.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );

    for id in [
        &stopped_implementing.id,
        &waiting.id,
        &integrating.id,
        &integrated.id,
        &serial.id,
    ] {
        let before = f.session(id);
        assert!(
            !f.store
                .requeue_independent_session_for_integration(id)
                .unwrap(),
            "{before:?}"
        );
        let after = f.session(id);
        assert_eq!(after.status, before.status);
        assert_eq!(after.independent_phase, before.independent_phase);
        assert_eq!(after.updated_at, before.updated_at);
    }

    // A row with no branch would sit on no queue.
    let orphan = Session::new_running("work", Path::new("/tmp/side")).as_independent();
    f.store.create_session(&orphan).unwrap();
    f.store
        .hold_connection()
        .execute(
            "UPDATE sessions SET status = 'error', independent_phase = 'integrating' WHERE id = ?1",
            params![orphan.id],
        )
        .unwrap();
    assert!(!f
        .store
        .requeue_independent_session_for_integration(&orphan.id)
        .unwrap());
}

#[test]
fn restart_takes_a_landed_session_back_to_implementing_with_a_new_base() {
    let f = fixture();
    let session = f.integrated();

    assert!(f
        .store
        .restart_independent_session_implementation(&session.id, NEW_BASE)
        .unwrap());

    let restarted = f.session(&session.id);
    assert_eq!(
        restarted.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert_eq!(restarted.independent_base_sha.as_deref(), Some(NEW_BASE));
    assert_eq!(
        restarted.status,
        SessionStatus::Completed,
        "the ordinary resume moves the status"
    );
    assert_eq!(restarted.created_at, 1000);
    assert!(restarted.updated_at > 2000);

    assert!(!f
        .store
        .restart_independent_session_implementation(&session.id, BASE)
        .unwrap());
    assert_eq!(
        f.session(&session.id).independent_base_sha.as_deref(),
        Some(NEW_BASE)
    );
}

#[test]
fn restart_refuses_sessions_that_have_not_landed() {
    let f = fixture();

    let implementing = f.implementing();
    let waiting = f.awaiting_integration();
    let integrating = f.integrating();
    let serial = f.serial_running();
    for id in [&implementing.id, &waiting.id, &integrating.id, &serial.id] {
        let before = f.session(id);
        assert!(!f
            .store
            .restart_independent_session_implementation(id, NEW_BASE)
            .unwrap());
        let after = f.session(id);
        assert_eq!(after.independent_phase, before.independent_phase);
        assert_eq!(after.independent_base_sha, before.independent_base_sha);
    }
}

#[test]
fn a_session_goes_round_the_whole_life() {
    let f = fixture();
    let session = f.integrated();
    let landed = f.session(&session.id);
    assert_eq!(landed.status, SessionStatus::Completed);
    assert_eq!(landed.independent_phase, Some(IndependentPhase::Integrated));

    // Continue: a new worktree, and the ordinary resume.
    assert!(f
        .store
        .restart_independent_session_implementation(&session.id, NEW_BASE)
        .unwrap());
    assert!(f.store.transition_to_running(&session.id).unwrap());
    assert!(f
        .store
        .park_independent_session_for_integration(&session.id)
        .unwrap());
    assert!(f
        .store
        .claim_independent_session_for_integration(&session.id)
        .unwrap());
    assert!(f
        .store
        .mark_independent_session_integrated(&session.id)
        .unwrap());

    let again = f.session(&session.id);
    assert_eq!(again.status, SessionStatus::Running);
    assert_eq!(again.independent_phase, Some(IndependentPhase::Integrated));
    assert_eq!(again.independent_base_sha.as_deref(), Some(NEW_BASE));
    assert_eq!(again.created_at, 1000);
}
