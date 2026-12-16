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
//! change) and on the store change feed.

use std::sync::{Arc, Mutex};

use crate::store::{ProjectActivity, Store};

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
