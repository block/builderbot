//! Tests for the independent commit session phase transitions: what each
//! write moves, what it leaves alone, and which rows it refuses.

use std::path::Path;

use rusqlite::params;

use super::models::*;
use super::Store;

const BASE: &str = "1111111111111111111111111111111111111111";
const NEW_BASE: &str = "2222222222222222222222222222222222222222";
/// The directory in a side worktree that a claim says its session runs in.
const SIDE_DIR: &str = "/worktrees/projects/project-1/independent/session-1";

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

/// The warning about it is made while the row is being read, with the
/// connection held, so it goes through the store's deferred log, which
/// writes it once the connection is released (see `deferred_log.rs`). A
/// plain `log::warn!` there never reaches this capture.
#[test]
fn an_unknown_stored_phase_is_reported_through_the_deferred_log() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::deferred_log::capture;

    let f = fixture();
    let session = f.implementing();
    f.store
        .hold_connection()
        .execute(
            "UPDATE sessions SET independent_phase = 'landed' WHERE id = ?1",
            params![session.id],
        )
        .unwrap();
    let written: Rc<RefCell<Vec<String>>> = Rc::default();
    let _capturing = capture::lines({
        let written = Rc::clone(&written);
        move |_, line| written.borrow_mut().push(line.to_string())
    });

    assert_eq!(
        f.store
            .get_session(&session.id)
            .unwrap()
            .unwrap()
            .independent_phase,
        None
    );

    assert_eq!(
        written.borrow().as_slice(),
        ["Unknown independent session phase: landed"]
    );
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

/// Provider metadata with a rate-limit episode's retry bookkeeping in it,
/// beside things that are not Staged's to drop.
fn metadata_with_retry_bookkeeping() -> serde_json::Value {
    serde_json::json!({
        "staged": {
            "rateLimitAutoRecovery": { "attempt": 3, "firstLimitedAt": 1 },
            "kept": true,
        },
        "sessionId": "provider-session",
    })
}

/// The same metadata once the episode is over.
fn metadata_without_retry_bookkeeping() -> serde_json::Value {
    serde_json::json!({ "staged": { "kept": true }, "sessionId": "provider-session" })
}

/// Parking is what an implementation's turn does in place of completing,
/// and a completed turn ends its rate-limit episode. The bookkeeping goes
/// from the parked row, so the landing does not start with the
/// implementation's attempts counted against it; the rest of the provider's
/// metadata stays.
#[test]
fn park_ends_the_implementations_rate_limit_episode() {
    let f = fixture();
    let session = f.implementing();
    f.store
        .merge_session_provider_metadata(&session.id, &metadata_with_retry_bookkeeping())
        .unwrap();

    assert!(f
        .store
        .park_independent_session_for_integration(&session.id)
        .unwrap());

    assert_eq!(
        f.session(&session.id).provider_metadata,
        Some(metadata_without_retry_bookkeeping())
    );

    // A row with no metadata, and one whose metadata is not JSON, park as
    // they are.
    let bare = f.implementing();
    assert!(f
        .store
        .park_independent_session_for_integration(&bare.id)
        .unwrap());
    assert_eq!(f.session(&bare.id).provider_metadata, None);
    let opaque = f.implementing();
    f.store
        .hold_connection()
        .execute(
            "UPDATE sessions SET provider_metadata = 'not json' WHERE id = ?1",
            params![opaque.id],
        )
        .unwrap();
    assert!(f
        .store
        .park_independent_session_for_integration(&opaque.id)
        .unwrap());
    let stored: String = f
        .store
        .hold_connection()
        .query_row(
            "SELECT provider_metadata FROM sessions WHERE id = ?1",
            params![opaque.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, "not json");
}

/// A requeue someone asked for starts the landing's retry count again, as a
/// manual resume of any other session does: a landing that had used up its
/// retries would otherwise give up at the first pause of every attempt
/// after it. It does so however the row ended, a pause included, since the
/// user resuming a paused landing is not the pause's own timer.
#[test]
fn a_requeue_that_was_asked_for_starts_the_retry_count_again() {
    let f = fixture();
    let stopped = f.integrating();
    f.end(
        &stopped.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    let failed = f.integrating();
    f.end(&failed.id, SessionStatus::Error, CompletionReason::Unknown);
    let paused = f.integrating();
    assert!(f
        .store
        .return_independent_session_to_awaiting_integration(&paused.id)
        .unwrap());
    assert!(f
        .store
        .transition_running_to_rate_limited(&paused.id, Some("limit"), None, None)
        .unwrap());

    for id in [&stopped.id, &failed.id, &paused.id] {
        f.store
            .merge_session_provider_metadata(id, &metadata_with_retry_bookkeeping())
            .unwrap();

        assert!(f
            .store
            .requeue_independent_session_for_integration(id)
            .unwrap());

        assert_eq!(
            f.session(id).provider_metadata,
            Some(metadata_without_retry_bookkeeping()),
            "{:?}",
            f.session(id).status
        );
    }
}

/// The automatic resume's requeue takes only a row that is still paused
/// for a rate limit or a network failure. A Stop that ended the pause first
/// keeps its `cancelled`, and the pause's retry bookkeeping stays on the
/// row for the claim to carry over.
#[test]
fn the_paused_requeue_takes_only_a_row_still_paused_for_a_limit() {
    let f = fixture();
    let pause = |session: &Session| {
        assert!(f
            .store
            .return_independent_session_to_awaiting_integration(&session.id)
            .unwrap());
        assert!(f
            .store
            .transition_running_to_rate_limited(
                &session.id,
                Some("limit"),
                Some("2026-01-01T00:00:00Z"),
                Some("network"),
            )
            .unwrap());
    };

    let paused = f.integrating();
    pause(&paused);
    let bookkeeping =
        serde_json::json!({ "staged": { "rateLimitAutoRecovery": { "attempt": 2 } } });
    f.store
        .merge_session_provider_metadata(&paused.id, &bookkeeping)
        .unwrap();
    f.backdate(&paused.id);
    assert!(f
        .store
        .requeue_paused_independent_session_for_integration(&paused.id)
        .unwrap());
    let requeued = f.session(&paused.id);
    assert_eq!(requeued.status, SessionStatus::Queued);
    assert_eq!(
        requeued.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(requeued.completion_reason, None);
    assert_eq!(requeued.rate_limit_resets_at, None);
    assert_eq!(requeued.rate_limit_kind, None);
    assert_eq!(requeued.created_at, 1000, "the row keeps its place");
    assert_eq!(requeued.provider_metadata, Some(bookkeeping));

    // Paused, then stopped: the Stop stands.
    let stopped = f.integrating();
    pause(&stopped);
    f.store
        .update_session_status(
            &stopped.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap();
    // Failed, not paused: Retry is the user's to ask for.
    let failed = f.integrating();
    f.end(&failed.id, SessionStatus::Error, CompletionReason::Crashed);
    // Paused while implementing: it resumes in its side worktree.
    let implementing = f.implementing();
    assert!(f
        .store
        .transition_running_to_rate_limited(&implementing.id, Some("limit"), None, None)
        .unwrap());
    // And the first row, which is already back on the queue.
    for id in [&stopped.id, &failed.id, &implementing.id, &paused.id] {
        let before = f.session(id);
        assert!(
            !f.store
                .requeue_paused_independent_session_for_integration(id)
                .unwrap(),
            "{before:?}"
        );
        assert_eq!(f.session(id).status, before.status);
        assert_eq!(f.session(id).independent_phase, before.independent_phase);
    }
}

/// Give `session` the commit row a landed session has: one with a SHA.
fn land_commit(f: &Fixture, session: &Session, sha: &str) -> Commit {
    let commit = Commit::new_with_sha(&f.branch.id, sha).with_session(&session.id);
    f.store.create_commit(&commit).unwrap();
    commit
}

/// A landed session whose restart was claimed and then stopped before its
/// new worktree was ready: at rest, implementing, with no base.
fn stopped_restart(f: &Fixture) -> Session {
    let session = f.integrated();
    land_commit(f, &session, LANDED);
    assert!(f
        .store
        .claim_independent_session_restart(&session.id)
        .unwrap());
    f.end(
        &session.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    session
}

const LANDED: &str = "3333333333333333333333333333333333333333";

#[test]
fn restart_claims_a_landed_session_as_running_and_implementing_with_no_base() {
    let f = fixture();
    let session = f.integrated();
    assert_eq!(
        f.session(&session.id).independent_base_sha.as_deref(),
        Some(BASE),
        "a landed session keeps the base it landed from"
    );

    assert!(f
        .store
        .claim_independent_session_restart(&session.id)
        .unwrap());

    let restarted = f.session(&session.id);
    assert_eq!(restarted.status, SessionStatus::Running);
    assert_eq!(
        restarted.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert_eq!(
        restarted.independent_base_sha, None,
        "no base is how the row says its worktree is still being prepared"
    );
    assert_eq!(restarted.owner_pid, Some(std::process::id()));
    assert_eq!(restarted.completion_reason, None);
    assert_eq!(
        restarted.agent_id.as_deref(),
        Some("agent-1"),
        "the conversation is the one the restart continues"
    );
    assert_eq!(restarted.created_at, 1000);
    assert!(restarted.updated_at > 2000);

    assert!(
        !f.store
            .claim_independent_session_restart(&session.id)
            .unwrap(),
        "a second claim of the same row loses"
    );
}

#[test]
fn restart_claims_a_landed_session_however_its_row_ended() {
    for status in [
        SessionStatus::Completed,
        SessionStatus::Cancelled,
        SessionStatus::Error,
    ] {
        let f = fixture();
        let session = f.integrating();
        assert!(f
            .store
            .mark_independent_session_integrated(&session.id)
            .unwrap());
        f.end(&session.id, status.clone(), CompletionReason::Interrupted);

        assert!(
            f.store
                .claim_independent_session_restart(&session.id)
                .unwrap(),
            "{status:?}"
        );
        assert_eq!(f.session(&session.id).error_message, None, "{status:?}");
    }
}

#[test]
fn restart_refuses_sessions_that_have_not_landed_or_are_still_running() {
    let f = fixture();

    let implementing = f.implementing();
    let waiting = f.awaiting_integration();
    let integrating = f.integrating();
    let serial = f.serial_running();
    // Landed, with the run that landed it still to write its end.
    let landing = f.integrating();
    assert!(f
        .store
        .mark_independent_session_integrated(&landing.id)
        .unwrap());
    for id in [
        &implementing.id,
        &waiting.id,
        &integrating.id,
        &serial.id,
        &landing.id,
    ] {
        let before = f.session(id);
        assert!(!f.store.claim_independent_session_restart(id).unwrap());
        let after = f.session(id);
        assert_eq!(after.status, before.status);
        assert_eq!(after.independent_phase, before.independent_phase);
        assert_eq!(after.independent_base_sha, before.independent_base_sha);
    }
}

#[test]
fn finishing_a_restart_records_the_base_once_on_the_claimed_row() {
    let f = fixture();
    let session = f.integrated();
    assert!(f
        .store
        .claim_independent_session_restart(&session.id)
        .unwrap());
    f.backdate(&session.id);

    assert!(f
        .store
        .finish_independent_session_restart(&session.id, NEW_BASE)
        .unwrap());
    let finished = f.session(&session.id);
    assert_eq!(finished.independent_base_sha.as_deref(), Some(NEW_BASE));
    assert_eq!(finished.status, SessionStatus::Running);
    assert_eq!(finished.updated_at, 2000, "the base is bookkeeping");

    assert!(
        !f.store
            .finish_independent_session_restart(&session.id, BASE)
            .unwrap(),
        "a row that has its base is no longer a restart in progress"
    );
    assert_eq!(
        f.session(&session.id).independent_base_sha.as_deref(),
        Some(NEW_BASE)
    );
}

#[test]
fn finishing_a_restart_loses_to_a_stop() {
    let f = fixture();
    let session = stopped_restart(&f);

    assert!(!f
        .store
        .finish_independent_session_restart(&session.id, NEW_BASE)
        .unwrap());
    let stopped = f.session(&session.id);
    assert_eq!(stopped.status, SessionStatus::Cancelled);
    assert_eq!(stopped.independent_base_sha, None);
}

#[test]
fn abandoning_a_stopped_restart_puts_the_session_back_as_landed() {
    let f = fixture();
    let session = stopped_restart(&f);
    f.backdate(&session.id);

    assert!(f
        .store
        .abandon_independent_session_restart(&session.id)
        .unwrap());
    let abandoned = f.session(&session.id);
    assert_eq!(
        abandoned.independent_phase,
        Some(IndependentPhase::Integrated)
    );
    assert_eq!(
        abandoned.status,
        SessionStatus::Cancelled,
        "the row keeps how the restart ended"
    );
    assert!(abandoned.updated_at > 2000);

    // And is continued by starting over again.
    assert!(f
        .store
        .claim_independent_session_restart(&session.id)
        .unwrap());
}

#[test]
fn abandoning_leaves_a_live_restart_and_every_other_row_alone() {
    let f = fixture();

    // Claimed and still being prepared.
    let live = f.integrated();
    land_commit(&f, &live, LANDED);
    assert!(f.store.claim_independent_session_restart(&live.id).unwrap());

    // Restarted, worktree ready, then stopped: an implementing session to
    // resume in place.
    let ready = f.integrated();
    land_commit(&f, &ready, "4444444444444444444444444444444444444444");
    assert!(f
        .store
        .claim_independent_session_restart(&ready.id)
        .unwrap());
    assert!(f
        .store
        .finish_independent_session_restart(&ready.id, NEW_BASE)
        .unwrap());
    f.end(
        &ready.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );

    // On its first round, with a worktree that was never made: its commit
    // is pending, so it has not landed.
    let first_round = Session::new_running("work", Path::new("/tmp/side"))
        .with_branch(&f.branch.id)
        .as_independent();
    f.store.create_session(&first_round).unwrap();
    f.store
        .create_commit(&Commit::new_pending(&f.branch.id).with_session(&first_round.id))
        .unwrap();
    f.end(
        &first_round.id,
        SessionStatus::Error,
        CompletionReason::Crashed,
    );

    let landed = f.integrated();
    let serial = f.serial_running();

    for id in [&live.id, &ready.id, &first_round.id, &landed.id, &serial.id] {
        let before = f.session(id);
        assert!(
            !f.store.abandon_independent_session_restart(id).unwrap(),
            "{before:?}"
        );
        let after = f.session(id);
        assert_eq!(after.independent_phase, before.independent_phase);
        assert_eq!(after.status, before.status);
    }
    assert_eq!(
        f.store
            .abandon_interrupted_independent_session_restarts()
            .unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn the_launch_pass_abandons_every_restart_that_was_cut_off() {
    let f = fixture();
    let mut cut_off = vec![stopped_restart(&f).id];
    let second = f.integrated();
    land_commit(&f, &second, "5555555555555555555555555555555555555555");
    assert!(f
        .store
        .claim_independent_session_restart(&second.id)
        .unwrap());
    f.end(
        &second.id,
        SessionStatus::Cancelled,
        CompletionReason::AppQuit,
    );
    cut_off.push(second.id);
    cut_off.sort();
    let untouched = f.implementing();

    assert_eq!(
        f.store
            .abandon_interrupted_independent_session_restarts()
            .unwrap(),
        cut_off
    );
    for id in &cut_off {
        assert_eq!(
            f.session(id).independent_phase,
            Some(IndependentPhase::Integrated)
        );
    }
    assert_eq!(
        f.session(&untouched.id).independent_phase,
        Some(IndependentPhase::Implementing)
    );
}

#[test]
fn a_round_with_nothing_to_land_returns_a_landed_session_to_integrated() {
    let f = fixture();
    let session = f.integrated();
    land_commit(&f, &session, LANDED);
    assert!(f
        .store
        .claim_independent_session_restart(&session.id)
        .unwrap());
    assert!(f
        .store
        .finish_independent_session_restart(&session.id, NEW_BASE)
        .unwrap());

    assert!(f
        .store
        .return_independent_session_to_integrated(&session.id)
        .unwrap());
    let returned = f.session(&session.id);
    assert_eq!(
        returned.independent_phase,
        Some(IndependentPhase::Integrated)
    );
    assert_eq!(
        returned.status,
        SessionStatus::Running,
        "the run's own terminal write ends the row"
    );
}

#[test]
fn a_first_round_with_nothing_to_land_stays_implementing() {
    let f = fixture();
    let session = f.implementing();
    f.store
        .create_commit(&Commit::new_pending(&f.branch.id).with_session(&session.id))
        .unwrap();

    assert!(!f
        .store
        .return_independent_session_to_integrated(&session.id)
        .unwrap());
    assert_eq!(
        f.session(&session.id).independent_phase,
        Some(IndependentPhase::Implementing)
    );

    // Nor does a restarted session that is no longer running.
    let stopped = stopped_restart(&f);
    assert!(!f
        .store
        .return_independent_session_to_integrated(&stopped.id)
        .unwrap());
}

#[test]
fn a_session_goes_round_the_whole_life() {
    let f = fixture();
    let session = f.integrated();
    let landed = f.session(&session.id);
    assert_eq!(landed.status, SessionStatus::Completed);
    assert_eq!(landed.independent_phase, Some(IndependentPhase::Integrated));

    // Continue: the claim, a new worktree, and its base.
    assert!(f
        .store
        .claim_independent_session_restart(&session.id)
        .unwrap());
    assert!(f
        .store
        .finish_independent_session_restart(&session.id, NEW_BASE)
        .unwrap());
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

// ── What the scheduler asks ────────────────────────────────────────────────

impl Fixture {
    /// An independent session still waiting for a parallel slot to start in.
    fn waiting_to_implement(&self) -> Session {
        let session = Session::new_queued("work")
            .with_branch(&self.branch.id)
            .as_independent();
        self.store.create_session(&session).unwrap();
        session
    }

    fn serial_queued(&self) -> Session {
        let session = Session::new_queued("work").with_branch(&self.branch.id);
        self.store.create_session(&session).unwrap();
        session
    }

    /// Stamp `created_at`, which is what orders the queue.
    fn created_at(&self, id: &str, created_at: i64) {
        self.store
            .hold_connection()
            .execute(
                "UPDATE sessions SET created_at = ?1 WHERE id = ?2",
                params![created_at, id],
            )
            .unwrap();
    }

    fn set_status(&self, id: &str, status: SessionStatus) {
        self.store
            .update_session_status(id, status, None, None)
            .unwrap();
    }
}

fn ids(sessions: &[Session]) -> Vec<&str> {
    sessions.iter().map(|session| session.id.as_str()).collect()
}

#[test]
fn the_queue_for_the_branch_worktree_leaves_out_sessions_waiting_to_implement() {
    let f = fixture();
    let waiting_to_implement = f.waiting_to_implement();
    let serial = f.serial_queued();
    let awaiting = f.awaiting_integration();
    f.created_at(&waiting_to_implement.id, 1);
    f.created_at(&awaiting.id, 2);
    f.created_at(&serial.id, 3);

    let in_worktree = f
        .store
        .get_queued_sessions_for_branch_worktree(&f.branch.id)
        .unwrap();
    assert_eq!(ids(&in_worktree), vec![&awaiting.id, &serial.id]);
    assert_eq!(
        in_worktree[0].independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );

    // The whole queue still has all three, oldest first: the drain, a branch
    // delete and "Push after current work" read that one.
    let all = f
        .store
        .get_queued_sessions_for_branch(&f.branch.id)
        .unwrap();
    assert_eq!(
        ids(&all),
        vec![&waiting_to_implement.id, &awaiting.id, &serial.id]
    );
}

#[test]
fn a_running_implementation_is_not_in_the_branch_worktree() {
    let f = fixture();
    let in_worktree = || {
        f.store
            .has_running_session_in_branch_worktree(&f.branch.id)
            .unwrap()
    };
    assert!(!in_worktree());

    let implementing = f.implementing();
    assert!(!in_worktree());
    // Every other reader of "has this branch a running session" still
    // counts it.
    assert!(f
        .store
        .has_running_session_for_branch(&f.branch.id)
        .unwrap());
    assert_eq!(
        ids(&f.store.get_busy_sessions_for_branch(&f.branch.id).unwrap()),
        vec![&implementing.id]
    );

    // Disconnected is busy like running, and still not in the worktree.
    f.set_status(&implementing.id, SessionStatus::Disconnected);
    assert!(!in_worktree());

    let integrating = f.integrating();
    assert!(in_worktree());
    // Landed and not yet ended, it is still there.
    assert!(f
        .store
        .mark_independent_session_integrated(&integrating.id)
        .unwrap());
    assert!(in_worktree());
    f.end(
        &integrating.id,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );
    assert!(!in_worktree());
}

#[test]
fn a_running_serial_session_is_in_the_branch_worktree() {
    let f = fixture();
    let serial = f.serial_running();
    assert!(f
        .store
        .has_running_session_in_branch_worktree(&f.branch.id)
        .unwrap());

    f.set_status(&serial.id, SessionStatus::Disconnected);
    assert!(f
        .store
        .has_running_session_in_branch_worktree(&f.branch.id)
        .unwrap());

    f.set_status(&serial.id, SessionStatus::Completed);
    assert!(!f
        .store
        .has_running_session_in_branch_worktree(&f.branch.id)
        .unwrap());
    // A queued one is not running.
    f.serial_queued();
    assert!(!f
        .store
        .has_running_session_in_branch_worktree(&f.branch.id)
        .unwrap());
}

#[test]
fn the_implementing_count_is_of_sessions_at_work_in_a_side_worktree() {
    let f = fixture();
    let count = || {
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap()
    };
    assert_eq!(count(), 0);

    // None of these hold a parallel slot.
    f.serial_running();
    f.serial_queued();
    f.waiting_to_implement();
    f.awaiting_integration();
    f.integrating();
    f.integrated();
    assert_eq!(count(), 0);

    let first = f.implementing();
    let second = f.implementing();
    let third = f.implementing();
    assert_eq!(count(), 3);

    // Disconnected still holds its slot: the turn may be running.
    f.set_status(&first.id, SessionStatus::Disconnected);
    assert_eq!(count(), 3);

    // Stopped, failed and paused sessions keep their phase and give the
    // slot up.
    f.set_status(&first.id, SessionStatus::Cancelled);
    assert_eq!(count(), 2);
    f.set_status(&second.id, SessionStatus::Error);
    assert_eq!(count(), 1);
    f.set_status(&third.id, SessionStatus::Paused);
    assert_eq!(count(), 0);
    for id in [&first.id, &second.id, &third.id] {
        assert_eq!(
            f.session(id).independent_phase,
            Some(IndependentPhase::Implementing)
        );
    }
}

#[test]
fn the_implementing_count_is_per_branch() {
    let f = fixture();
    f.implementing();
    let other = Branch::new(&f.branch.project_id, "other", "main");
    f.store.create_branch(&other).unwrap();

    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        1
    );
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&other.id)
            .unwrap(),
        0
    );
    assert!(f
        .store
        .get_unlanded_independent_sessions_for_branch(&other.id)
        .unwrap()
        .is_empty());
}

#[test]
fn unlanded_sessions_are_every_phase_but_integrated_in_any_status() {
    let f = fixture();
    let unlanded = || {
        f.store
            .get_unlanded_independent_sessions_for_branch(&f.branch.id)
            .unwrap()
    };

    // Serial sessions have no side worktree to strand, whatever they are
    // doing; nor has a session whose commits are on the branch.
    f.serial_running();
    f.serial_queued();
    f.integrated();
    assert!(unlanded().is_empty());

    let waiting_to_implement = f.waiting_to_implement();
    let implementing = f.implementing();
    let stopped = f.implementing();
    let finished_without_commits = f.implementing();
    let awaiting = f.awaiting_integration();
    let integrating = f.integrating();
    f.set_status(&stopped.id, SessionStatus::Cancelled);
    f.set_status(&finished_without_commits.id, SessionStatus::Completed);
    let expected = [
        &waiting_to_implement,
        &implementing,
        &stopped,
        &finished_without_commits,
        &awaiting,
        &integrating,
    ];
    for (i, session) in expected.iter().enumerate() {
        f.created_at(&session.id, 10 * (expected.len() - i) as i64);
    }

    // Oldest first.
    let mut ordered: Vec<&str> = expected.iter().map(|s| s.id.as_str()).collect();
    ordered.reverse();
    assert_eq!(ids(&unlanded()), ordered);

    // Landing takes a session off the list.
    assert!(f
        .store
        .mark_independent_session_integrated(&integrating.id)
        .unwrap());
    assert!(!ids(&unlanded()).contains(&integrating.id.as_str()));
}

/// The rows a launch has to look at: in the integrating phase, ended by
/// an app quit or `queued`. Not the ones a run owns or settled.
#[test]
fn lists_the_integrations_a_quit_left_without_a_run() {
    let f = fixture();
    let interrupted = || {
        f.store
            .get_independent_sessions_interrupted_integrating()
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect::<Vec<_>>()
    };

    // Owned by a run, or by the dead-owner recovery.
    f.integrating();
    // Settled by their runs: a Stop, and a failure.
    let stopped = f.integrating();
    f.end(
        &stopped.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    let failed = f.integrating();
    f.end(
        &failed.id,
        SessionStatus::Error,
        CompletionReason::TurnComplete,
    );
    // Other phases, whatever ended them.
    let implementing = f.implementing();
    f.end(
        &implementing.id,
        SessionStatus::Cancelled,
        CompletionReason::AppQuit,
    );
    f.awaiting_integration();
    f.integrated();
    // A serial session a quit ended.
    let serial = f.serial_running();
    f.end(
        &serial.id,
        SessionStatus::Cancelled,
        CompletionReason::AppQuit,
    );
    assert!(interrupted().is_empty());

    let cancelled = f.integrating();
    f.end(
        &cancelled.id,
        SessionStatus::Cancelled,
        CompletionReason::AppQuit,
    );
    let errored = f.integrating();
    f.end(&errored.id, SessionStatus::Error, CompletionReason::AppQuit);
    // What the launch resume's plain re-queue would make of one.
    let queued = f.integrating();
    f.end(
        &queued.id,
        SessionStatus::Cancelled,
        CompletionReason::AppQuit,
    );
    assert!(f.store.transition_app_quit_to_queued(&queued.id).unwrap());
    for (i, id) in [&cancelled.id, &errored.id, &queued.id].iter().enumerate() {
        f.store
            .hold_connection()
            .execute(
                "UPDATE sessions SET created_at = ?1 WHERE id = ?2",
                params![100 * (i as i64 + 1), id],
            )
            .unwrap();
    }

    // Oldest first.
    assert_eq!(interrupted(), [cancelled.id, errored.id, queued.id.clone()]);

    // Back in the waiting phase, a row is no longer one of them.
    assert!(f
        .store
        .return_independent_session_to_awaiting_integration(&queued.id)
        .unwrap());
    assert!(!interrupted().contains(&queued.id));
}

// ── Converting a queued serial session ──────────────────────────────────────

/// A serial session that is waiting on its branch's queue and has never
/// started.
fn serial_queued(f: &Fixture) -> Session {
    let session = Session::new_queued("work").with_branch(&f.branch.id);
    f.store.create_session(&session).unwrap();
    f.backdate(&session.id);
    f.session(&session.id)
}

/// The conversion refuses `session`, whose `agent_id` is what it expects,
/// and writes nothing.
#[track_caller]
fn assert_not_converted(f: &Fixture, session: &Session) {
    let before = f.session(&session.id);
    assert!(!f
        .store
        .claim_queued_session_as_independent(
            &session.id,
            before.agent_id.as_deref(),
            "claude",
            SIDE_DIR
        )
        .unwrap());
    assert_eq!(
        format!("{:?}", f.session(&session.id)),
        format!("{before:?}"),
        "the row is as it was"
    );
}

#[test]
fn converting_moves_a_queued_serial_row_to_running_and_implementing_together() {
    let f = fixture();
    let session = serial_queued(&f);
    f.store
        .merge_session_provider_metadata(&session.id, &serde_json::json!({ "stale": true }))
        .unwrap();
    f.backdate(&session.id);

    assert!(f
        .store
        .claim_queued_session_as_independent(&session.id, None, "claude", SIDE_DIR)
        .unwrap());

    let claimed = f.session(&session.id);
    assert_eq!(claimed.status, SessionStatus::Running);
    assert_eq!(
        claimed.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert_eq!(claimed.provider.as_deref(), Some("claude"));
    assert_eq!(claimed.owner_pid, Some(std::process::id()));
    assert_eq!(
        claimed.provider_metadata, None,
        "a new turn starts without the last one's metadata"
    );
    assert_eq!(claimed.independent_base_sha, None);
    assert_eq!(
        claimed.working_dir, SIDE_DIR,
        "it says where it will work from the write that makes it `running` there"
    );
    assert_eq!(claimed.agent_id, None);
    assert_eq!(claimed.prompt, "work");
    assert_eq!(claimed.created_at, 1000, "it keeps its place in the order");
    assert!(claimed.updated_at > 2000);
    // It is one of the branch's implementations from the same write.
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        1
    );

    // Only one claim wins.
    assert!(!f
        .store
        .claim_queued_session_as_independent(&session.id, None, "claude", SIDE_DIR)
        .unwrap());
}

/// The harness that was checked for the mode replaces whatever the row
/// named, in the same write.
#[test]
fn converting_pins_the_provider_it_is_given() {
    let f = fixture();
    let session = Session::new_queued("work")
        .with_branch(&f.branch.id)
        .with_provider("codex");
    f.store.create_session(&session).unwrap();

    assert!(f
        .store
        .claim_queued_session_as_independent(&session.id, None, "goose", SIDE_DIR)
        .unwrap());
    assert_eq!(f.session(&session.id).provider.as_deref(), Some("goose"));
}

/// A serial session that an immediate start inserted, and that came back
/// to the queue before it reached its agent, names the branch's own
/// worktree. The conversion replaces that: the session never works there.
#[test]
fn converting_replaces_the_directory_a_serial_row_named() {
    let f = fixture();
    let mut session = Session::new_queued("work")
        .with_branch(&f.branch.id)
        .with_agent("pending-1");
    session.working_dir = "/worktrees/feature".to_string();
    f.store.create_session(&session).unwrap();

    assert!(f
        .store
        .claim_queued_session_as_independent(&session.id, Some("pending-1"), "claude", SIDE_DIR)
        .unwrap());
    assert_eq!(f.session(&session.id).working_dir, SIDE_DIR);
}

// ── Claiming a queued implementation ────────────────────────────────────────

/// A session that waits on the queue for a parallel slot is queued with no
/// working directory. The claim that makes it `running` names it, so the
/// row is never `running` in the implementing phase without one.
#[test]
fn claiming_a_queued_implementation_names_where_it_will_run() {
    let f = fixture();
    let session = Session::new_queued("work")
        .with_branch(&f.branch.id)
        .as_independent();
    f.store.create_session(&session).unwrap();
    f.store
        .merge_session_provider_metadata(&session.id, &serde_json::json!({ "stale": true }))
        .unwrap();
    f.backdate(&session.id);
    assert_eq!(f.session(&session.id).working_dir, "");

    assert!(f
        .store
        .claim_queued_implementation(&session.id, SIDE_DIR)
        .unwrap());

    let claimed = f.session(&session.id);
    assert_eq!(claimed.status, SessionStatus::Running);
    assert_eq!(
        claimed.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert_eq!(claimed.working_dir, SIDE_DIR);
    assert_eq!(claimed.independent_base_sha, None);
    assert_eq!(claimed.owner_pid, Some(std::process::id()));
    assert_eq!(
        claimed.provider_metadata, None,
        "a new turn starts without the last one's metadata"
    );
    assert_eq!(claimed.prompt, "work");
    assert_eq!(claimed.created_at, 1000, "it keeps its place in the order");
    assert!(claimed.updated_at > 2000);

    // Only one claim wins.
    assert!(!f
        .store
        .claim_queued_implementation(&session.id, "/elsewhere")
        .unwrap());
    assert_eq!(f.session(&session.id).working_dir, SIDE_DIR);
}

/// A session that ran before and was put back on the queue keeps the
/// directory it ran in.
#[test]
fn claiming_a_queued_implementation_keeps_a_directory_the_row_names() {
    let f = fixture();
    let session = f.implementing();
    f.store
        .hold_connection()
        .execute(
            "UPDATE sessions SET status = 'queued' WHERE id = ?1",
            params![session.id],
        )
        .unwrap();

    assert!(f
        .store
        .claim_queued_implementation(&session.id, SIDE_DIR)
        .unwrap());
    let claimed = f.session(&session.id);
    assert_eq!(claimed.status, SessionStatus::Running);
    assert_eq!(claimed.working_dir, "/tmp/side");
}

/// It takes a row that is `queued` in the implementing phase and no other,
/// and a row it refuses is left as it was.
#[test]
fn claiming_a_queued_implementation_refuses_every_other_row() {
    let f = fixture();
    let refused = |session: &Session| {
        let before = f.session(&session.id);
        assert!(!f
            .store
            .claim_queued_implementation(&session.id, SIDE_DIR)
            .unwrap());
        assert_eq!(
            format!("{:?}", f.session(&session.id)),
            format!("{before:?}"),
            "the row is as it was"
        );
    };

    // A serial session on the queue: the ordinary claim's, or a conversion's.
    refused(&serial_queued(&f));
    // Already at work, and past its implementation.
    refused(&f.implementing());
    refused(&f.awaiting_integration());
    refused(&f.integrating());
    refused(&f.integrated());
    // Stopped while it waited.
    let stopped = Session::new_queued("work")
        .with_branch(&f.branch.id)
        .as_independent();
    f.store.create_session(&stopped).unwrap();
    f.store
        .update_session_status(
            &stopped.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap();
    refused(&stopped);

    assert!(!f
        .store
        .claim_queued_implementation("no-such-session", SIDE_DIR)
        .unwrap());
}

#[test]
fn converting_refuses_rows_that_are_not_a_queued_serial_session() {
    let f = fixture();

    // Independent already: waiting to implement, at work, waiting to land,
    // landing, landed.
    let waiting = Session::new_queued("work")
        .with_branch(&f.branch.id)
        .as_independent();
    f.store.create_session(&waiting).unwrap();
    assert_not_converted(&f, &waiting);
    assert_not_converted(&f, &f.implementing());
    assert_not_converted(&f, &f.awaiting_integration());
    assert_not_converted(&f, &f.integrating());
    assert_not_converted(&f, &f.integrated());

    // A serial session that is no longer waiting: running, or ended.
    let running = f.serial_running();
    assert_not_converted(&f, &running);
    f.end(
        &running.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    assert_not_converted(&f, &running);

    // Cancelled while it waited.
    let cancelled = serial_queued(&f);
    assert!(f
        .store
        .transition_from_queued(
            &cancelled.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap());
    assert_not_converted(&f, &cancelled);

    // A pipeline: it makes no commits of its own to land.
    let mut pipeline = Session::new_queued("rebase").with_branch(&f.branch.id);
    pipeline.pipeline = Some(PipelineExecution::from_steps(&[]).with_kind(PipelineKind::Rebase));
    f.store.create_session(&pipeline).unwrap();
    assert_not_converted(&f, &pipeline);

    // A session of no branch has no queue to have waited on.
    let project_session = Session::new_queued("work");
    f.store.create_session(&project_session).unwrap();
    assert_not_converted(&f, &project_session);

    // A row that is not there.
    assert!(!f
        .store
        .claim_queued_session_as_independent("no-such-session", None, "claude", SIDE_DIR)
        .unwrap());
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        1,
        "only the implementation the fixture made"
    );
}

/// The row is taken only as the caller read it. One that gained a
/// conversation since (launch resume re-queues a session a quit cut short
/// with its `agent_id`) has work in the branch's worktree.
#[test]
fn converting_takes_the_row_only_with_the_agent_id_it_was_read_with() {
    let f = fixture();

    // Read with no agent, and it has one now.
    let requeued = f.serial_running();
    f.end(
        &requeued.id,
        SessionStatus::Cancelled,
        CompletionReason::AppQuit,
    );
    assert!(f.store.transition_app_quit_to_queued(&requeued.id).unwrap());
    let before = f.session(&requeued.id);
    assert_eq!(before.status, SessionStatus::Queued);
    assert!(!f
        .store
        .claim_queued_session_as_independent(&requeued.id, None, "claude", SIDE_DIR)
        .unwrap());
    assert_eq!(
        format!("{:?}", f.session(&requeued.id)),
        format!("{before:?}")
    );

    // Read with one agent id, and it has none, or another.
    let fresh = serial_queued(&f);
    assert!(!f
        .store
        .claim_queued_session_as_independent(&fresh.id, Some("pending-1"), "claude", SIDE_DIR)
        .unwrap());
    f.store
        .set_agent_session_id(&fresh.id, "pending-2")
        .unwrap();
    f.backdate(&fresh.id);
    assert!(!f
        .store
        .claim_queued_session_as_independent(&fresh.id, Some("pending-1"), "claude", SIDE_DIR)
        .unwrap());
    let stored = f.session(&fresh.id);
    assert_eq!(stored.status, SessionStatus::Queued);
    assert_eq!(stored.independent_phase, None);
    assert_eq!(stored.updated_at, 2000);

    // Read as it is.
    assert!(f
        .store
        .claim_queued_session_as_independent(&fresh.id, Some("pending-2"), "claude", SIDE_DIR)
        .unwrap());
    assert_eq!(
        f.session(&fresh.id).agent_id.as_deref(),
        Some("pending-2"),
        "the start that follows replaces it"
    );
}
