//! Project activity: when each project's most recent top-level session
//! finished, for sorting projects by "Last updated".
//!
//! Read-only and derived ([`Store::list_project_activity`]) from each
//! session's own finish time: a session no other session spawned, reaching a
//! real end, success or failure. Sorting stays in the frontend, which already
//! holds each project's creation time and uses it for a project with no
//! finished session. The frontend loads this lazily, only while a sort uses
//! it, and refetches when a session finishes, when a session's wake-up goes
//! away (the wake-up service giving up on one, or removing one it delivered
//! to a turn that has already ended, finishes its session with no status
//! change), on the store change feed, and on
//! [`PROJECT_ACTIVITY_CHANGED_EVENT`], for a finish that none of those
//! announces.

use std::sync::{Arc, Mutex};

use crate::store::{ProjectActivity, Store};

/// The event a client hears when a top-level session finished and nothing
/// else says so: no `session-status-changed`, no wake-up going away, nothing
/// on the store change feed.
///
/// Its one emitter is an immediate pull (`prs::pull`), whose marker session
/// ends `completed` or `error`, which records a finish, and is deliberately
/// not announced as a status change. The event names no session and carries
/// no payload: all a client does with it is read the activity again, and no
/// status listener hears it.
pub(crate) const PROJECT_ACTIVITY_CHANGED_EVENT: &str = "project-activity-changed";

/// Tell every client that the answer of [`get_project_activity`] may have
/// moved. For after the write that records the finish, so the read the event
/// asks for finds it.
pub(crate) fn announce_project_activity_changed<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
) {
    crate::web_server::emit_to_all(app_handle, PROJECT_ACTIVITY_CHANGED_EVENT, ());
}

/// A read over the finish times of the top-level sessions, run on the
/// blocking pool so a wait on the store never holds the window. A session
/// starting, pausing, waiting on its child sessions or being stopped moves
/// nothing here; a top-level session finishing does.
///
/// As for every command in `OFFLOADED_COMMANDS`, only the store handle
/// lookup may run inline: an `async fn` command runs on a runtime worker,
/// where a store lock wait would stall timers and event sockets instead.
#[tauri::command]
pub async fn get_project_activity(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
) -> Result<Vec<ProjectActivity>, String> {
    let store = crate::get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store.list_project_activity().map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("get_project_activity task failed: {e}"))?
}
