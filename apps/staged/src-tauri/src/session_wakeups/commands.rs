//! The wake-up's commands, for a native window. A browser client sends the
//! same ones through `web_server::dispatch`, which calls the same bodies.
//!
//! Each reaches the store, so each runs on the blocking pool.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::store::Store;

use super::changed::{emit_changed, wakeup_state, wakeup_states, SessionWakeupState};

/// The session's wake-up right now: whether one is armed and what it waits
/// on.
///
/// `session-wakeup-changed` is emitted on change, so a client that starts
/// listening while a session is already waiting (a reloaded window, a project
/// opened later) has missed the event that said so. This is how it catches
/// up. Answers the cleared default for a session with no wake-up.
#[tauri::command(rename_all = "camelCase")]
pub async fn get_session_wakeup(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    session_id: String,
) -> Result<SessionWakeupState, String> {
    let store = crate::get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || wakeup_state(&store, &session_id))
        .await
        .map_err(|e| format!("get_session_wakeup task failed: {e}"))?
}

/// [`get_session_wakeup`] for every session a client shows, in one request
/// and one store read: the wake-ups armed among `session_ids`, keyed by
/// session. A session with none armed has no entry.
///
/// A project's notes list asks about each of its finished sessions, and a
/// reconnected client about every session it knows. One request per session
/// was one blocking-pool handoff and one store reader per row, all sent at
/// once, for an answer that is nearly always "none".
#[tauri::command(rename_all = "camelCase")]
pub async fn get_session_wakeups(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    session_ids: Vec<String>,
) -> Result<HashMap<String, SessionWakeupState>, String> {
    let store = crate::get_store(&store)?;
    crate::store::store_blocking(move || wakeup_states(&store, &session_ids))
        .await
        .map_err(|e| format!("get_session_wakeups task failed: {e}"))?
}

/// Stop the session waiting: remove its wake-up without waking it. Returns
/// whether it had one.
///
/// The sessions it was waiting on are left running. The session itself is
/// already idle, so nothing else changes: it stays as its last turn left it,
/// and the user's next message resumes it as usual.
#[tauri::command(rename_all = "camelCase")]
pub async fn cancel_session_wakeup(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    app_handle: tauri::AppHandle,
    session_id: String,
) -> Result<bool, String> {
    let store = crate::get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        cancel_session_wakeup_impl(&store, &app_handle, &session_id)
    })
    .await
    .map_err(|e| format!("cancel_session_wakeup task failed: {e}"))?
}

/// [`cancel_session_wakeup`]'s body, for both transports.
pub(crate) fn cancel_session_wakeup_impl<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    session_id: &str,
) -> Result<bool, String> {
    let was_armed = super::arm::clear(store, session_id)?;
    if was_armed {
        log::info!("[session_wakeups] the wake-up for {session_id} was cancelled on request");
        emit_changed(app_handle, store, session_id);
    }
    Ok(was_armed)
}
