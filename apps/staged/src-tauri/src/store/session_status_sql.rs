//! SQL for the `sessions` reads that pick rows by `status`.
//!
//! The background services ask these on a timer (every 15 s to 60 s, about
//! ten times a minute between them) and each wants a handful of rows out of
//! thousands. They are answered from `idx_sessions_status`
//! (`status, completion_reason`, migration 0052). Without it each one reads
//! the whole table, and because `status` is stored after `prompt` in the row,
//! reading the table means following every prompt's overflow chain.
//!
//! The statements live here, apart from the `Store` methods that run them in
//! `sessions.rs`, so `session_status_sql_tests.rs` can ask SQLite for the plan
//! of exactly the text the store runs.

use super::sessions::{qualified_session_columns, SESSION_COLUMNS};

/// [`super::Store::get_running_sessions`]. No parameters.
pub(super) fn running_sessions_sql() -> String {
    format!(
        "SELECT {SESSION_COLUMNS}
         FROM sessions WHERE status = 'running'"
    )
}

/// [`super::Store::other_running_local_session_ids_of_provider`]. `?1` is the
/// provider and `?2` the session left out.
///
/// The ids of the `running` sessions of one agent that run on this machine:
/// a session with no branch (a project session, a Pikchr sub-session) or on
/// a branch with no workspace. Asked when a turn fails with `auth_required`
/// and each time its run asks whether to resume it
/// (`session_runner::auth_resume`): every few seconds for two minutes at
/// the most, by a session that has just failed that way, and never on a
/// standing timer. The running rows come from the status index, and each
/// one's branch from its primary key.
pub(super) fn other_running_local_session_ids_of_provider_sql() -> &'static str {
    "SELECT s.id
     FROM sessions s
     LEFT JOIN branches b ON b.id = s.branch_id
     WHERE s.status = 'running' AND s.provider = ?1 AND s.id <> ?2
       AND b.workspace_name IS NULL
     ORDER BY s.created_at ASC"
}

/// [`super::Store::get_detached_sessions`]. `?1` is the completion reason.
pub(super) fn detached_sessions_sql() -> String {
    format!(
        "SELECT {SESSION_COLUMNS}
         FROM sessions WHERE status = 'error' AND completion_reason = ?1
         ORDER BY updated_at ASC"
    )
}

/// [`super::Store::get_hold_stopped_sessions_awaiting_note`]. `?1` is the
/// completion reason and `?2` the storing-claim suffix.
pub(super) fn hold_stopped_sessions_awaiting_note_sql() -> String {
    let columns = qualified_session_columns("s");
    format!(
        "SELECT {columns}
         FROM sessions s
         INNER JOIN branches b ON b.id = s.branch_id
         WHERE s.status = 'completed' AND s.completion_reason = ?1
           AND b.workspace_name IS NOT NULL
           AND (s.error_message IS NULL
                OR substr(s.error_message, -length(?2)) = ?2)
           AND (EXISTS (SELECT 1 FROM notes n WHERE n.session_id = s.id AND n.content = '')
                OR EXISTS (SELECT 1 FROM project_notes p WHERE p.session_id = s.id AND p.content = ''))
         ORDER BY s.updated_at ASC"
    )
}

/// [`super::Store::get_disconnected_sessions`]. No parameters.
pub(super) fn disconnected_sessions_sql() -> String {
    format!(
        "SELECT {SESSION_COLUMNS}
         FROM sessions WHERE status = 'disconnected'
         ORDER BY created_at ASC"
    )
}

/// [`super::Store::get_active_sessions`]. No parameters.
pub(super) fn active_sessions_sql() -> String {
    format!(
        "SELECT {SESSION_COLUMNS}
         FROM sessions WHERE status IN ('running', 'queued', 'disconnected')
         ORDER BY created_at ASC"
    )
}

/// [`super::Store::get_rate_limited_paused_sessions`]. No parameters.
pub(super) fn rate_limited_paused_sessions_sql() -> String {
    format!(
        "SELECT {SESSION_COLUMNS}
         FROM sessions
         WHERE status = 'paused' AND completion_reason = 'rate_limited'
         ORDER BY updated_at ASC"
    )
}

/// [`super::Store::get_independent_sessions_interrupted_integrating`]. `?1`
/// is the integrating phase and `?2` the app-quit completion reason.
///
/// Asked once, at launch, before any queue is kicked. Both halves of the
/// `OR` name a status, so each is answered from the index and the phase is
/// read only off the rows that come back.
pub(super) fn independent_sessions_interrupted_integrating_sql() -> String {
    format!(
        "SELECT {SESSION_COLUMNS}
         FROM sessions
         WHERE independent_phase = ?1
           AND (status = 'queued'
                OR (status IN ('cancelled', 'error') AND completion_reason = ?2))
         ORDER BY created_at ASC"
    )
}

/// [`super::Store::get_completed_sessions_for_branch_since`]. `?1` is the
/// branch id and `?2` the earliest `updated_at`.
///
/// The `+` in front of `status` keeps this on the branch index: a term
/// written `+column = …` is one no index can serve. With no statistics table
/// SQLite scores `status = 'completed'` and `branch_id = ?1` the same and
/// takes `idx_sessions_status`, which is the wrong one here: `completed` is
/// nearly every row in the table, and each of them would be fetched, prompt
/// and pipeline chains included, to look at its `branch_id`.
///
/// It is not `INDEXED BY idx_sessions_branch`, which says the same more
/// plainly, because that fails to prepare if the index is ever renamed or
/// dropped. This form would only be slower.
pub(super) fn completed_sessions_for_branch_since_sql() -> String {
    format!(
        "SELECT {SESSION_COLUMNS}
         FROM sessions
         WHERE +status = 'completed' AND branch_id = ?1 AND updated_at >= ?2
         ORDER BY created_at ASC"
    )
}
