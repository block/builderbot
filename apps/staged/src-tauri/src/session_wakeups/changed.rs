//! What a client is told about a session's wake-up: whether one is armed,
//! and what it waits on.
//!
//! "Waiting on repo sessions" is a presentation of a session that is
//! `completed`, not a status of its own, as the background hold is of one
//! that is `running`. So it travels the same way: `session-wakeup-changed`
//! is emitted when a session's wake-up is armed, replaced, delivered or
//! removed, and `get_session_wakeup` answers for a client that was not
//! listening when that happened (`get_session_wakeups`, for all the sessions
//! such a client shows in one read).
//!
//! The event carries the wake-up as it is when the event is built, read from
//! the store, not a description of what changed. Whoever changed it only has
//! to say which session.

use std::collections::HashMap;

use serde::Serialize;

use crate::store::{SessionWakeup, Store, WakeupMode};

/// The event a client hears when a session's wake-up changes.
pub(crate) const WAKEUP_CHANGED_EVENT: &str = "session-wakeup-changed";

/// A session's wake-up, as `get_session_wakeup` answers it.
///
/// The cleared default (`armed: false`) is the answer for a session with no
/// wake-up armed, so there is no not-found case to handle.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWakeupState {
    /// Whether Staged will start a turn in the session when the sessions it
    /// waits on end.
    pub armed: bool,
    /// `all` or `any` of the sessions; `None` when not armed.
    pub mode: Option<WakeupMode>,
    /// The sessions waited on, by session id; empty when not armed.
    pub target_session_ids: Vec<String>,
    /// When (ms) the session is woken even if they have not ended.
    pub check_in_at: Option<i64>,
    /// When (ms) the wake-up was armed.
    pub armed_at: Option<i64>,
}

impl From<Option<SessionWakeup>> for SessionWakeupState {
    fn from(wakeup: Option<SessionWakeup>) -> Self {
        let Some(wakeup) = wakeup else {
            return Self::default();
        };
        Self {
            armed: true,
            mode: Some(wakeup.mode),
            target_session_ids: wakeup
                .targets
                .into_iter()
                .map(|target| target.session_id)
                .collect(),
            check_in_at: wakeup.check_in_at,
            armed_at: Some(wakeup.created_at),
        }
    }
}

/// Payload of `session-wakeup-changed`: a [`SessionWakeupState`] plus the
/// routing context clients filter on.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWakeupEvent {
    pub session_id: String,
    #[serde(flatten)]
    pub wakeup: SessionWakeupState,
    /// The project whose note the session writes, when it is a project
    /// session.
    pub project_id: Option<String>,
}

/// The session's wake-up as a client sees it.
pub(crate) fn wakeup_state(store: &Store, session_id: &str) -> Result<SessionWakeupState, String> {
    store
        .get_session_wakeup(session_id)
        .map(Into::into)
        .map_err(|e| e.to_string())
}

/// The wake-ups armed among `session_ids` as a client sees them, keyed by
/// session, read under one store reader. A session with none armed has no
/// entry: the cleared default is what [`wakeup_state`] would answer for it,
/// and most sessions asked about have none.
///
/// A list longer than one request may name is refused before the store is
/// asked anything (`store::MAX_IDS_PER_REQUEST`). This is the body of the
/// command and of the web route, so both refuse it.
pub(crate) fn wakeup_states(
    store: &Store,
    session_ids: &[String],
) -> Result<HashMap<String, SessionWakeupState>, String> {
    crate::store::check_id_count("sessionIds", session_ids.len())?;
    let armed = store
        .get_session_wakeups(session_ids)
        .map_err(|e| e.to_string())?;
    Ok(armed
        .into_iter()
        .map(|(session_id, wakeup)| (session_id, Some(wakeup).into()))
        .collect())
}

/// Tell clients that the session's wake-up changed, with what it is now.
///
/// Reads the store, so call it off the main thread. A failed read is logged
/// and nothing is emitted: the client keeps what it last heard until it asks.
pub(crate) fn emit_changed<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    store: &Store,
    session_id: &str,
) {
    let wakeup = match wakeup_state(store, session_id) {
        Ok(wakeup) => wakeup,
        Err(e) => {
            log::warn!("[session_wakeups] could not read the wake-up for {session_id}: {e}");
            return;
        }
    };
    let project_id = store
        .get_project_note_by_session(session_id)
        .ok()
        .flatten()
        .map(|note| note.project_id);
    crate::web_server::emit_to_all(
        app_handle,
        WAKEUP_CHANGED_EVENT,
        SessionWakeupEvent {
            session_id: session_id.to_string(),
            wakeup,
            project_id,
        },
    );
}
