//! What clients hear about a wake-up: the state `get_session_wakeup`
//! answers, the `session-wakeup-changed` event, the cancel command, and what
//! the end of a run does to a wake-up.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tauri::test::MockRuntime;
use tauri::Listener;

use super::super::changed::{emit_changed, wakeup_state, SessionWakeupState, WAKEUP_CHANGED_EVENT};
use super::super::commands::cancel_session_wakeup_impl;
use super::super::run_ended;
use super::pass::run_parent_turn;
use super::{fixture, Fixture};
use crate::store::{self, CompletionReason, SessionStatus, WakeupMode};

fn mock_app() -> tauri::App<MockRuntime> {
    tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app")
}

/// Every `session-wakeup-changed` payload the app emits from here on.
fn wakeup_events(app: &tauri::App<MockRuntime>) -> Arc<Mutex<Vec<Value>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    app.handle().listen_any(WAKEUP_CHANGED_EVENT, move |event| {
        seen.lock()
            .unwrap()
            .push(serde_json::from_str(event.payload()).unwrap());
    });
    events
}

fn taken(events: &Mutex<Vec<Value>>) -> Vec<Value> {
    std::mem::take(&mut *events.lock().unwrap())
}

/// Make the fixture's waiting session a project session: the one that
/// writes its project's note.
fn give_project_note(f: &Fixture) -> String {
    let note = store::ProjectNote::new(&f.branch.project_id, "Plan", "").with_session(&f.parent.id);
    f.store.create_project_note(&note).unwrap();
    note.project_id
}

// =============================================================================
// The state
// =============================================================================

#[test]
fn a_session_with_no_wake_up_answers_the_cleared_state() {
    let f = fixture();

    let state = wakeup_state(&f.store, &f.parent.id).unwrap();

    assert_eq!(state, SessionWakeupState::default());
    assert_eq!(
        serde_json::to_value(&state).unwrap(),
        json!({
            "armed": false,
            "mode": null,
            "targetSessionIds": [],
            "checkInAt": null,
            "armedAt": null,
        })
    );
    // A session that does not exist is no different to a client.
    assert_eq!(
        wakeup_state(&f.store, "no-such-session").unwrap(),
        SessionWakeupState::default()
    );
}

#[test]
fn an_armed_wake_up_names_its_sessions_and_its_times() {
    let f = fixture();
    let (first, first_target) = f.note_child();
    let (second, second_target) = f.note_child();
    let wakeup = f.arm(WakeupMode::Any, &[&first_target, &second_target]);

    let state = wakeup_state(&f.store, &f.parent.id).unwrap();

    assert_eq!(
        serde_json::to_value(&state).unwrap(),
        json!({
            "armed": true,
            "mode": "any",
            "targetSessionIds": [first.id, second.id],
            "checkInAt": wakeup.check_in_at,
            "armedAt": wakeup.created_at,
        })
    );
    assert!(wakeup.check_in_at.is_some(), "a check-in is always set");
}

// =============================================================================
// The event
// =============================================================================

#[test]
fn the_event_carries_the_wake_up_as_it_is_and_the_project_it_belongs_to() {
    let f = fixture();
    let project_id = give_project_note(&f);
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let app = mock_app();
    let events = wakeup_events(&app);

    emit_changed(app.handle(), &f.store, &f.parent.id);

    assert_eq!(
        taken(&events),
        vec![json!({
            "sessionId": f.parent.id,
            "projectId": project_id,
            "armed": true,
            "mode": "all",
            "targetSessionIds": [child.id],
            "checkInAt": wakeup.check_in_at,
            "armedAt": wakeup.created_at,
        })]
    );
}

#[test]
fn the_event_for_a_session_outside_a_project_note_names_no_project() {
    let f = fixture();
    let app = mock_app();
    let events = wakeup_events(&app);

    emit_changed(app.handle(), &f.store, &f.parent.id);

    let events = taken(&events);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["sessionId"], json!(f.parent.id));
    assert_eq!(events[0]["projectId"], Value::Null);
    assert_eq!(events[0]["armed"], json!(false));
}

// =============================================================================
// Cancelling
// =============================================================================

#[test]
fn cancelling_removes_the_wake_up_and_tells_clients_once() {
    let f = fixture();
    let project_id = give_project_note(&f);
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    let app = mock_app();
    let events = wakeup_events(&app);

    assert!(cancel_session_wakeup_impl(&f.store, app.handle(), &f.parent.id).unwrap());

    assert_eq!(f.armed(), None);
    let heard = taken(&events);
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert_eq!(heard[0]["sessionId"], json!(f.parent.id));
    assert_eq!(heard[0]["projectId"], json!(project_id));
    assert_eq!(heard[0]["armed"], json!(false));
    assert_eq!(heard[0]["targetSessionIds"], json!([]));
    // Neither session is touched: the one it waited on keeps running, and
    // the waiting one stays as its last turn left it.
    assert_eq!(f.status(&child.id), SessionStatus::Running);
    assert_eq!(f.status(&f.parent.id), SessionStatus::Completed);

    // With nothing armed there is nothing to cancel and nothing to say.
    assert!(!cancel_session_wakeup_impl(&f.store, app.handle(), &f.parent.id).unwrap());
    assert!(taken(&events).is_empty());
}

// =============================================================================
// The end of a run
// =============================================================================

#[test]
fn a_stopped_or_failed_run_takes_the_wake_up_with_it_at_once() {
    // The last two are a Stop the row does not show: one pressed while a
    // finished turn was being recorded, and one during a turn's wait on
    // background work. The runner says so (`stop_requested`).
    for (status, reason, stop_requested) in [
        (
            SessionStatus::Cancelled,
            CompletionReason::Interrupted,
            true,
        ),
        (SessionStatus::Error, CompletionReason::Crashed, false),
        (
            SessionStatus::Completed,
            CompletionReason::TurnComplete,
            true,
        ),
        (
            SessionStatus::Completed,
            CompletionReason::HoldStopped,
            true,
        ),
    ] {
        let f = fixture();
        let (_child, target) = f.note_child();
        f.arm(WakeupMode::All, &[&target]);
        let app = mock_app();
        let events = wakeup_events(&app);

        run_parent_turn(&f, status.clone(), reason);
        run_ended(&f.store, app.handle(), &f.parent.id, stop_requested);

        // No pass has run: the runner applied the rule itself.
        assert_eq!(f.armed(), None, "{status:?}");
        let heard = taken(&events);
        assert_eq!(heard.len(), 1, "{status:?}: {heard:?}");
        assert_eq!(heard[0]["sessionId"], json!(f.parent.id));
        assert_eq!(heard[0]["armed"], json!(false));
    }
}

#[test]
fn a_turn_that_finishes_keeps_the_wake_up_and_asks_for_a_pass() {
    let f = fixture();
    let (_child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let app = mock_app();
    let events = wakeup_events(&app);

    run_parent_turn(&f, SessionStatus::Completed, CompletionReason::TurnComplete);
    let raises = f.store.session_status_signal().raises();
    run_ended(&f.store, app.handle(), &f.parent.id, false);

    assert_eq!(f.armed(), Some(wakeup));
    assert!(taken(&events).is_empty(), "nothing changed for a client");
    assert_eq!(
        f.store.session_status_signal().raises(),
        raises + 1,
        "the pass that found the runner still holding the session is run again"
    );
}

/// The agent process exiting under a turn's wait on background work records
/// `completed`/`hold_stopped`, the same row a Stop during that wait leaves.
/// Nobody stopped this run, so its wake-up stays, as a queued follow-up
/// would still be sent.
#[test]
fn an_agent_exit_under_the_hold_keeps_the_wake_up() {
    let f = fixture();
    let (_child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let app = mock_app();
    let events = wakeup_events(&app);

    run_parent_turn(&f, SessionStatus::Completed, CompletionReason::HoldStopped);
    run_ended(&f.store, app.handle(), &f.parent.id, false);

    assert_eq!(f.armed(), Some(wakeup));
    assert!(taken(&events).is_empty());
}

#[test]
fn a_run_the_quit_ended_keeps_the_wake_up() {
    let f = fixture();
    let (_child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let app = mock_app();
    let events = wakeup_events(&app);

    run_parent_turn(&f, SessionStatus::Cancelled, CompletionReason::AppQuit);
    run_ended(&f.store, app.handle(), &f.parent.id, false);

    assert_eq!(f.armed(), Some(wakeup));
    assert!(taken(&events).is_empty());
}

#[test]
fn the_end_of_a_run_with_no_wake_up_changes_nothing() {
    let f = fixture();
    let app = mock_app();
    let events = wakeup_events(&app);

    run_parent_turn(&f, SessionStatus::Cancelled, CompletionReason::Interrupted);
    let raises = f.store.session_status_signal().raises();
    run_ended(&f.store, app.handle(), &f.parent.id, false);

    assert!(taken(&events).is_empty());
    assert_eq!(f.store.session_status_signal().raises(), raises);
}
