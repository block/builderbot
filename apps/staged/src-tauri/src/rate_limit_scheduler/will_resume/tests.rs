use std::path::Path;

use serde_json::json;

use super::super::{
    build_recovery_state, is_actionable_for_auto_resume, is_due, metadata_for_state,
    pause_for_rate_limit, PauseAccounting, RateLimitAutoRecovery, MAX_AUTO_RETRY_ATTEMPTS,
    NETWORK_PAUSE_KIND,
};
use super::{manual_resume_reason, ManualResumeReason};
use crate::store::{
    CompletionReason, MessageRole, Project, ProjectNote, Session, SessionStatus, Store,
};

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

/// A running session with an agent session to reload.
fn running_session(store: &Store) -> Session {
    let session = Session::new_running("test", Path::new("/tmp")).with_agent("agent-session");
    store.create_session(&session).unwrap();
    session
}

fn pause(store: &Store, session_id: &str, kind: Option<&str>, now: i64) {
    assert!(pause_for_rate_limit(
        store,
        None,
        session_id,
        Some("Internal error: API Error: Unable to connect to API (ECONNREFUSED)"),
        None,
        kind,
        now,
    )
    .unwrap());
}

/// The row as every reader gets it: through the store's row mapper.
fn row(store: &Store, session_id: &str) -> Session {
    store.get_session(session_id).unwrap().unwrap()
}

fn state(
    existing: Option<&RateLimitAutoRecovery>,
    kind: Option<&str>,
    accounting: PauseAccounting,
    now: i64,
    blocker: Option<&str>,
) -> RateLimitAutoRecovery {
    build_recovery_state(existing, kind, accounting, None, now, blocker, 0)
}

/// Every state the scheduler writes, by whether it resumes the row and, if
/// not, why. The reasons are the ones stored in the bookkeeping.
#[test]
fn each_stored_state_says_whether_a_resume_is_coming() {
    let network = Some(NETWORK_PAUSE_KIND);
    let at_the_cap = RateLimitAutoRecovery {
        attempt: MAX_AUTO_RETRY_ATTEMPTS,
        ..state(None, None, PauseAccounting::Counted, 10_000, None)
    };
    let a_day_old = state(None, None, PauseAccounting::Counted, 10_000, None);

    let cases = [
        (
            state(None, network, PauseAccounting::Waiting, 10_000, None),
            "network_wait",
            true,
            None,
        ),
        (
            state(None, None, PauseAccounting::Counted, 10_000, None),
            "backoff",
            true,
            None,
        ),
        (
            state(None, network, PauseAccounting::Counted, 10_000, None),
            "backoff",
            true,
            None,
        ),
        (
            state(
                None,
                network,
                PauseAccounting::Waiting,
                10_000,
                Some("pending_tool_call"),
            ),
            "pending_tool_call",
            false,
            Some(ManualResumeReason::ToolCallMayHaveBeenRunning),
        ),
        (
            state(
                None,
                None,
                PauseAccounting::Counted,
                10_000,
                Some("missing_agent_session_id"),
            ),
            "missing_agent_session_id",
            false,
            Some(ManualResumeReason::NoAgentSession),
        ),
        (
            state(
                None,
                network,
                PauseAccounting::ProbesExhausted,
                10_000,
                None,
            ),
            "probe_limit_exceeded",
            false,
            Some(ManualResumeReason::GaveUpRetrying),
        ),
        (
            state(
                Some(&at_the_cap),
                None,
                PauseAccounting::Counted,
                20_000,
                None,
            ),
            "retry_cap_exceeded",
            false,
            Some(ManualResumeReason::GaveUpRetrying),
        ),
        (
            state(
                Some(&a_day_old),
                None,
                PauseAccounting::Counted,
                10_000 + DAY_MS + 1,
                None,
            ),
            "retry_window_elapsed",
            false,
            Some(ManualResumeReason::GaveUpRetrying),
        ),
    ];

    for (state, reason, coming, manual) in cases {
        assert_eq!(state.reason.as_deref(), Some(reason));
        assert_eq!(state.resume_is_coming(), coming, "{reason}");
        // A state says why no resume is coming exactly when none is.
        assert_eq!(state.manual_resume_reason(), manual, "{reason}");
        assert_eq!(manual.is_none(), coming, "{reason}");
        // The tick admits a row only if a resume is coming, and then only
        // once its retry time has passed.
        let far_future = i64::MAX;
        assert_eq!(is_due(&state, far_future), coming, "{reason}");
    }
}

/// A resume the scheduler means to make is not due before its retry time,
/// and is still coming.
#[test]
fn a_resume_that_is_not_due_yet_is_still_coming() {
    let backoff = state(None, None, PauseAccounting::Counted, 10_000, None);
    let retry_at = backoff.next_retry_at.expect("a backoff has a retry time");

    assert!(backoff.resume_is_coming());
    assert!(!is_due(&backoff, retry_at - 1));
    assert!(is_due(&backoff, retry_at));
}

#[test]
fn a_network_pause_waiting_for_the_gate_will_resume() {
    let store = Store::in_memory().unwrap();
    let session = running_session(&store);
    assert!(!row(&store, &session.id).will_auto_resume);

    pause(&store, &session.id, Some(NETWORK_PAUSE_KIND), 10_000);

    assert!(row(&store, &session.id).will_auto_resume);
}

#[test]
fn an_api_limit_pause_on_its_backoff_will_resume() {
    let store = Store::in_memory().unwrap();
    let session = running_session(&store);

    pause(&store, &session.id, None, 10_000);

    assert!(row(&store, &session.id).will_auto_resume);
}

/// The reported symptom: a session marked manual-only when it paused.
#[test]
fn a_pause_with_a_tool_call_that_may_be_running_will_not_resume() {
    let store = Store::in_memory().unwrap();
    let session = running_session(&store);
    store
        .add_session_message(&session.id, MessageRole::User, "run the migration")
        .unwrap();
    store
        .add_session_message(&session.id, MessageRole::ToolCall, "{}")
        .unwrap();

    pause(&store, &session.id, Some(NETWORK_PAUSE_KIND), 10_000);

    let paused = row(&store, &session.id);
    assert_eq!(paused.status, SessionStatus::Paused);
    assert_eq!(
        paused.completion_reason,
        Some(CompletionReason::RateLimited)
    );
    assert!(!paused.will_auto_resume);
    assert_eq!(
        manual_resume_reason(&paused),
        Some(ManualResumeReason::ToolCallMayHaveBeenRunning)
    );
}

#[test]
fn a_pause_with_no_agent_session_will_not_resume() {
    let store = Store::in_memory().unwrap();
    let session = Session::new_running("test", Path::new("/tmp"));
    store.create_session(&session).unwrap();

    pause(&store, &session.id, None, 10_000);

    let paused = row(&store, &session.id);
    assert!(!paused.will_auto_resume);
    assert_eq!(
        manual_resume_reason(&paused),
        Some(ManualResumeReason::NoAgentSession)
    );
}

#[test]
fn a_pause_the_scheduler_gave_up_on_will_not_resume() {
    let store = Store::in_memory().unwrap();
    let session = running_session(&store);
    pause(&store, &session.id, Some(NETWORK_PAUSE_KIND), 10_000);
    let waiting = row(&store, &session.id);
    assert!(waiting.will_auto_resume);
    assert_eq!(manual_resume_reason(&waiting), None);

    let gave_up = state(
        None,
        Some(NETWORK_PAUSE_KIND),
        PauseAccounting::ProbesExhausted,
        20_000,
        None,
    );
    store
        .merge_session_provider_metadata(&session.id, &metadata_for_state(&gave_up))
        .unwrap();

    let paused = row(&store, &session.id);
    assert!(!paused.will_auto_resume);
    assert_eq!(
        manual_resume_reason(&paused),
        Some(ManualResumeReason::GaveUpRetrying)
    );
}

/// A manual-only row whose reason this build does not know was still held
/// back by something, so it is read as the case that must not be resumed
/// blindly.
#[test]
fn an_unknown_manual_only_reason_reads_as_the_unsafe_case() {
    let held_back = RateLimitAutoRecovery {
        reason: Some("held_by_a_later_build".to_string()),
        ..state(
            None,
            None,
            PauseAccounting::Counted,
            10_000,
            Some("pending_tool_call"),
        )
    };

    assert_eq!(
        held_back.manual_resume_reason(),
        Some(ManualResumeReason::ToolCallMayHaveBeenRunning)
    );
}

/// The values the project tool's description names.
#[test]
fn the_reasons_are_reported_under_the_names_the_tool_description_uses() {
    assert_eq!(
        ManualResumeReason::ToolCallMayHaveBeenRunning.as_str(),
        "tool_call_may_have_been_running"
    );
    assert_eq!(
        ManualResumeReason::NoAgentSession.as_str(),
        "no_agent_session"
    );
    assert_eq!(
        ManualResumeReason::GaveUpRetrying.as_str(),
        "gave_up_retrying"
    );
}

/// A paused row with no bookkeeping is one the pause path never writes. The
/// scheduler would still pick it up, but nothing is promised for it until
/// its bookkeeping says so.
#[test]
fn a_paused_row_with_no_bookkeeping_promises_nothing() {
    let store = Store::in_memory().unwrap();
    let session = running_session(&store);
    assert!(store
        .transition_running_to_rate_limited(&session.id, None, None, Some(NETWORK_PAUSE_KIND))
        .unwrap());

    let paused = row(&store, &session.id);
    assert_eq!(paused.provider_metadata, None);
    assert!(is_actionable_for_auto_resume(&paused));
    assert!(!paused.will_auto_resume);
    // Nor is it left for a person: the next tick writes its bookkeeping.
    assert_eq!(manual_resume_reason(&paused), None);
}

/// Manual-only bookkeeping left on a row that was resumed says nothing about
/// it either: it is running, not waiting for a person.
#[test]
fn only_a_paused_session_has_a_manual_resume_reason() {
    let store = Store::in_memory().unwrap();
    let session = running_session(&store);
    let held_back = metadata_for_state(&state(
        None,
        Some(NETWORK_PAUSE_KIND),
        PauseAccounting::Waiting,
        10_000,
        Some("pending_tool_call"),
    ));
    store
        .merge_session_provider_metadata(&session.id, &held_back)
        .unwrap();

    assert_eq!(manual_resume_reason(&row(&store, &session.id)), None);
}

/// Bookkeeping left on a row that is not paused says nothing about it: a
/// resumed session is running, and an ended one is over.
#[test]
fn only_a_paused_session_will_resume() {
    let store = Store::in_memory().unwrap();
    let waiting = metadata_for_state(&state(
        None,
        Some(NETWORK_PAUSE_KIND),
        PauseAccounting::Waiting,
        10_000,
        None,
    ));

    let running = running_session(&store);
    store
        .merge_session_provider_metadata(&running.id, &waiting)
        .unwrap();
    assert!(!row(&store, &running.id).will_auto_resume);

    let stopped = running_session(&store);
    pause(&store, &stopped.id, Some(NETWORK_PAUSE_KIND), 10_000);
    assert!(row(&store, &stopped.id).will_auto_resume);
    store
        .update_session_status(
            &stopped.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap();
    store
        .merge_session_provider_metadata(&stopped.id, &waiting)
        .unwrap();
    assert!(!row(&store, &stopped.id).will_auto_resume);
}

/// The app reads the answer as `willAutoResume` on the session it is sent.
/// It is worked out from the row, so one sent back is not taken on trust.
#[test]
fn the_session_payload_carries_the_answer_and_never_reads_it_back() {
    let store = Store::in_memory().unwrap();
    let session = running_session(&store);
    pause(&store, &session.id, Some(NETWORK_PAUSE_KIND), 10_000);

    let mut payload = serde_json::to_value(row(&store, &session.id)).unwrap();
    assert_eq!(payload["willAutoResume"], json!(true));

    payload["status"] = json!("completed");
    let read_back: Session = serde_json::from_value(payload).unwrap();
    assert!(!read_back.will_auto_resume);
}

/// A project notes row has no session of its own to read: it copies the
/// answer of the session behind it, in the list and in the single-note
/// refresh a status change triggers.
#[test]
fn a_project_note_row_copies_its_sessions_answer() {
    let store = Store::in_memory().unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let note_for = |mid_tool_call: bool| {
        let session = running_session(&store);
        if mid_tool_call {
            store
                .add_session_message(&session.id, MessageRole::ToolCall, "{}")
                .unwrap();
        }
        let note = ProjectNote::new(&project.id, "", "").with_session(&session.id);
        store.create_project_note(&note).unwrap();
        pause(&store, &session.id, Some(NETWORK_PAUSE_KIND), 10_000);
        (session, note)
    };
    let (waiting_session, waiting) = note_for(false);
    let (manual_session, manual) = note_for(true);
    let written = ProjectNote::new(&project.id, "Pasted", "Body");
    store.create_project_note(&written).unwrap();

    let notes = store.list_project_notes_with_status(&project.id).unwrap();
    let listed = |id: &str| notes.iter().find(|note| note.id == id).unwrap();
    assert!(listed(&waiting.id).will_auto_resume);
    assert!(!listed(&manual.id).will_auto_resume);
    assert!(!listed(&written.id).will_auto_resume);
    assert_eq!(
        serde_json::to_value(listed(&waiting.id)).unwrap()["willAutoResume"],
        json!(true)
    );

    let refreshed = |session_id: &str| {
        store
            .get_project_note_by_session_with_status(session_id)
            .unwrap()
            .unwrap()
    };
    assert!(refreshed(&waiting_session.id).will_auto_resume);
    assert!(!refreshed(&manual_session.id).will_auto_resume);
}
