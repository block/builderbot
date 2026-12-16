//! The announcement of the branches stacked on a pushed branch, followed
//! from the store's feed to both wires: the Tauri event a desktop window
//! listens to and the WebSocket broadcast a browser client does.
//!
//! The first end-to-end run saw a stacked branch's chips missing after a
//! push in the web client and in the desktop webview. The fix is one
//! publish to the feed (`stack::moved_on_origin`), so it holds for both
//! only if the feed reaches both. This runs the forwarding task ([`run`])
//! with [`emit_to_all`] on a mock app, as [`spawn`] does on the real one.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tauri::{Listener, Manager};
use tokio::sync::broadcast;

use super::*;
use crate::stack::moved_on_origin::announce_branches_stacked_on;
use crate::store::Store;
use crate::test_utils::stack_project::StackProject;
use crate::web_server::WebEvent;

#[tokio::test]
async fn a_pushed_branchs_children_are_announced_to_desktop_windows_and_web_clients() {
    let (feed, _) = broadcast::channel(64);
    let store = Store::in_memory().unwrap().with_change_sender(feed.clone());
    let project = StackProject::with_store(store);
    let parent = project.branch("feat-a", "origin/main");
    let child = project.branch("feat-b", "origin/feat-a");
    let _grandchild = project.branch("feat-c", "origin/feat-b");
    // Subscribed after the rows are written, so only the announcement is
    // forwarded.
    let changes = feed.subscribe();

    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app");
    let (web, mut web_client) = broadcast::channel::<WebEvent>(16);
    app.manage(web);
    let desktop: Arc<Mutex<Vec<Value>>> = Arc::default();
    let heard = Arc::clone(&desktop);
    app.listen_any("branch-changed", move |event| {
        heard
            .lock()
            .unwrap()
            .push(serde_json::from_str(event.payload()).unwrap());
    });
    let handle = app.handle().clone();
    let forwarding = tokio::spawn(run(changes, move |event, payload| {
        emit_to_all(&handle, event, payload);
    }));

    announce_branches_stacked_on(&project.store, &parent.id);

    let expected = json!({ "branchId": child.id, "projectId": project.project.id });
    // The desktop emit comes first in `emit_to_all`, so once a web client
    // has the event a desktop window has it too.
    let to_web = tokio::time::timeout(Duration::from_secs(30), web_client.recv())
        .await
        .expect("the announcement reaches web clients")
        .unwrap();
    assert_eq!(to_web.event_name, "branch-changed");
    assert_eq!(
        serde_json::from_str::<Value>(&to_web.payload).unwrap(),
        json!({ "event": "branch-changed", "payload": expected })
    );
    assert_eq!(*desktop.lock().unwrap(), vec![expected]);
    assert!(
        web_client.try_recv().is_err(),
        "one event, for the one branch stacked directly on the pushed one"
    );
    forwarding.abort();
}
