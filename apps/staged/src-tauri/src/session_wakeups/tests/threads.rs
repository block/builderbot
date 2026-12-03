//! Where a pass makes its store calls. The pass is polled by a runtime
//! worker, and a store call made there holds the worker for as long as the
//! call waits for a connection. So each one is made on the blocking pool,
//! and in the background lane, where its reads leave readers free for a
//! window.
//!
//! And where the command a window asks about many sessions with makes its
//! one: on the blocking pool as well, in the foreground lane.

use std::sync::{Arc, Mutex};

use tauri::Manager;

use super::pass::run_parent_turn;
use super::{fixture, Resumes};
use crate::store::call_watch::assert_offloaded;
use crate::store::Store;
use crate::store::{CompletionReason, SessionStatus, WakeupMode};

use super::super::commands::get_session_wakeups;
use super::super::pass::PassReport;

#[tokio::test]
async fn a_pass_that_leaves_a_wake_up_waiting_keeps_the_store_off_its_thread() {
    let f = fixture();
    let (_child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    let resumes = Resumes::default();

    let watcher = f.store.watch_calls();
    assert_eq!(f.pass(&resumes).await, PassReport::default());

    let calls = watcher.calls();
    assert_offloaded(&calls, true, "a pass that leaves its row waiting");
    assert!(calls.iter().all(|call| !call.write), "{calls:?}");
}

#[tokio::test]
async fn a_pass_that_delivers_keeps_the_store_off_its_thread() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let resumes = Resumes::default();

    let watcher = f.store.watch_calls();
    let report = f.pass(&resumes).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);

    // The rows read, the summaries of what ended, the claim and the row's
    // removal: all of it, writes included.
    let calls = watcher.calls();
    assert_offloaded(&calls, true, "a pass that delivers");
    assert!(calls.iter().any(|call| call.write), "{calls:?}");
    drop(watcher);
    assert_eq!(resumes.sessions(), vec![f.parent.id.clone()]);
    assert_eq!(f.armed(), None);
}

#[tokio::test]
async fn a_pass_that_drops_a_wake_up_keeps_the_store_off_its_thread() {
    let f = fixture();
    let (_child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    // The user sends a message, then stops that turn.
    run_parent_turn(&f, SessionStatus::Cancelled, CompletionReason::Interrupted);
    let resumes = Resumes::default();

    let watcher = f.store.watch_calls();
    let report = f.pass(&resumes).await;
    assert_eq!(report.dropped, vec![f.parent.id.clone()]);

    let calls = watcher.calls();
    assert_offloaded(&calls, true, "a pass that drops its row");
    assert!(calls.iter().any(|call| call.write), "{calls:?}");
    drop(watcher);
    assert_eq!(f.armed(), None);
}

/// A window asks about every session it shows in one command. The command
/// is an `async fn`, polled by a runtime worker; its read is one handoff to
/// the blocking pool and one reader, however many sessions are named, and
/// it is in the foreground lane: somebody is waiting for the answer.
#[tokio::test]
async fn the_command_for_many_sessions_reads_once_off_its_thread() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    let mut asked = vec![f.parent.id.clone(), child.id.clone()];
    asked.extend((0..40).map(|n| format!("no-such-session-{n}")));
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app");
    app.manage(Mutex::new(Some(Arc::clone(&f.store))));

    let watcher = f.store.watch_calls();
    let states = get_session_wakeups(app.state::<Mutex<Option<Arc<Store>>>>(), asked)
        .await
        .unwrap();

    let calls = watcher.calls();
    assert_offloaded(&calls, false, "the command for many sessions' wake-ups");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(!calls[0].write, "{calls:?}");
    assert_eq!(states.keys().collect::<Vec<_>>(), vec![&f.parent.id]);
    assert!(states[&f.parent.id].armed);
}

/// One request holds one reader for as long as its list is, so the list has
/// a limit. A request over it is refused by name, with no reader taken; one
/// at the limit is answered. The body is the web route's too, so the route
/// refuses the same request.
#[tokio::test]
async fn a_request_naming_too_many_sessions_is_refused_before_the_store() {
    use super::super::changed::wakeup_states;
    use crate::store::MAX_IDS_PER_REQUEST;

    let f = fixture();
    let (_child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app");
    app.manage(Mutex::new(Some(Arc::clone(&f.store))));
    // The session that is waiting, last: an answer reached every id.
    let ids = |count: usize| -> Vec<String> {
        (1..count)
            .map(|n| format!("no-such-session-{n}"))
            .chain([f.parent.id.clone()])
            .collect()
    };

    let watcher = f.store.watch_calls();
    let refused = get_session_wakeups(
        app.state::<Mutex<Option<Arc<Store>>>>(),
        ids(MAX_IDS_PER_REQUEST + 1),
    )
    .await
    .unwrap_err();
    assert!(
        refused.contains("sessionIds")
            && refused.contains(&format!("at most {MAX_IDS_PER_REQUEST}")),
        "{refused}"
    );
    assert_eq!(watcher.calls(), vec![], "a refused request reads nothing");
    // The web route's body, called as the route calls it.
    assert_eq!(
        wakeup_states(&f.store, &ids(MAX_IDS_PER_REQUEST + 1)).unwrap_err(),
        refused
    );
    assert_eq!(watcher.calls(), vec![]);

    let states = get_session_wakeups(
        app.state::<Mutex<Option<Arc<Store>>>>(),
        ids(MAX_IDS_PER_REQUEST),
    )
    .await
    .expect("a request at the limit is answered");
    assert_eq!(states.keys().collect::<Vec<_>>(), vec![&f.parent.id]);
    assert_eq!(watcher.calls().len(), 1, "one reader for the whole list");
}
