//! A user's Stop of a project session stops the repo sessions it started.
//!
//! A project session hands its work to repo sessions (`start_repo_session`,
//! in the project MCP server) and each of them carries its id as
//! `sessions.parent_session_id`. Stopping the project session used to end
//! only its own turn: the repo sessions it had queued still started, and
//! the ones running ran on, for a session that was no longer there to read
//! what they made.
//!
//! [`cancel_session_impl`](super::cancel_session_impl), the body of a Stop
//! for every transport that can carry one (the window's Stop, the web
//! dispatcher's `cancel_session` arm, and through that arm `stagedctl
//! session cancel`), starts this once it has stopped a session that was
//! live. Nothing else does but a delete of a session the user stopped
//! (below). A project session whose turn ends by itself —
//! completed, failed, or paused on a provider limit or a lost network —
//! has usually left its repo sessions running on purpose, to be woken when
//! they end (`wake_when_repo_sessions_end`), and a quit ends a session
//! with a reason of its own, which is not the user asking for its work to
//! stop.
//!
//! Each child is cancelled the way the parent's own `cancel_repo_session`
//! tool cancels it ([`cancel_repo_session`]), so it ends `cancelled` with
//! `completion_reason = project_session_interrupted`, and that is what the
//! project session reads from `wait_for_repo_session` if it is resumed.
//!
//! The list of children is read once, just after the Stop. A repo session
//! the stopped turn starts after that, from a tool call it had already
//! made, is cancelled by the tool, which asks the turn it was served for
//! whether the user stopped it. That record outlasts the turn's registry
//! entry, so the answer is the same for a call that lands after the
//! stopped turn has ended, or after the session has been resumed: see
//! [`parent_stop_requested`](crate::project_mcp::cancel::parent_stop_requested).
//! What is left is a Stop of a session with no turn running (a paused or
//! queued row) while a call from its previous turn is still being served:
//! that turn ended by itself, and its record holds no Stop.
//!
//! # A delete of the stopped session
//!
//! The children are found by `sessions.parent_session_id`, and that column
//! is `ON DELETE SET NULL`: once the parent's row is gone, so is the list.
//! The window stops a session before it deletes the session's item
//! (`deleteSessionLinkedItem`), and the Stop returns before the task
//! [`spawn`] starts has read the list, so the delete can get there first.
//! The children would then run on with no parent and no log line.
//!
//! So the two bodies that delete a session which can be a parent
//! ([`delete_session_impl`](super::delete_session_impl) and
//! `note_commands::delete_project_note_impl`) do not rely on that task.
//! They are on the blocking pool already, and run the same cascade
//! themselves before the row goes
//! ([`cancel_children_of_deleted_session`]), for a session the user
//! stopped: one the delete itself is stopping, or one a Stop has already
//! ended. A session that ended by itself keeps its children through its
//! delete, as it keeps them otherwise. Running the cascade from both the
//! task and the delete is safe: each cancels what it finds that has not
//! ended, and a child that has ended is left as it ended.

use std::sync::Arc;

use crate::project_mcp::cancel::cancel_repo_session;
use crate::session_runner::SessionRegistry;
use crate::store::{CompletionReason, Session, SessionStatus, Store};

/// Cancel the repo sessions `parent_session_id` started, on the blocking
/// pool.
///
/// Off the caller's thread because a Stop runs on the main one, where it
/// has to (`web_server::blocking_guard_tests::SYNCHRONOUS_BLOCKING_ALLOWED`
/// says why), and this is a store read and several writes for each child.
/// The Stop of the parent is done by the time this is called and does not
/// wait for it, so nothing that goes wrong here keeps the parent running.
pub(super) fn spawn<R: tauri::Runtime>(
    store: Arc<Store>,
    registry: Arc<SessionRegistry>,
    app_handle: tauri::AppHandle<R>,
    parent_session_id: String,
) -> tauri::async_runtime::JoinHandle<()> {
    tauri::async_runtime::spawn_blocking(move || {
        cancel_children_of_stopped_session(&store, &registry, &app_handle, &parent_session_id);
    })
}

/// Cancel every repo session `parent_session_id` started that has not
/// ended: queued, running, disconnected or paused, which for an
/// independent commit session is every phase short of having landed.
/// Returns how many it cancelled.
///
/// Only that parent's. A session the user started on the same branch, or
/// another project session did, has another parent or none. A child that
/// has completed, failed or been cancelled is not on the list, and neither
/// its row nor its artifact is touched.
pub(crate) fn cancel_children_of_stopped_session<R: tauri::Runtime>(
    store: &Store,
    registry: &SessionRegistry,
    app_handle: &tauri::AppHandle<R>,
    parent_session_id: &str,
) -> usize {
    let children = match store.list_unended_repo_child_session_ids(parent_session_id) {
        Ok(children) => children,
        Err(e) => {
            log::warn!(
                "Failed to list the repo sessions of stopped session {parent_session_id}; \
                 they are left running: {e}"
            );
            return 0;
        }
    };
    if children.is_empty() {
        return 0;
    }
    log::info!(
        "Session {parent_session_id} was stopped; cancelling the {} repo session(s) it started \
         that have not ended",
        children.len()
    );
    cancel_each(parent_session_id, &children, |child| {
        cancel_repo_session(store, registry, app_handle, child)
    })
}

/// Cancel the repo sessions `session_id` started, for a delete of that
/// session, if the session was stopped by the user. Returns how many it
/// cancelled. Call it before the row is deleted, which is what clears the
/// children's link to it.
///
/// `row` is the session as the delete read it, before it cancelled
/// anything, and `stopped_live_turn` is what the delete's own
/// `registry.cancel` answered: both are needed to tell a Stop, and the
/// delete has them already (see [`deleted_session_was_stopped`]).
///
/// Synchronous store work and several writes for each child, so only for
/// a caller on the blocking pool. Both deletes are.
pub(crate) fn cancel_children_of_deleted_session<R: tauri::Runtime>(
    store: &Store,
    registry: &SessionRegistry,
    app_handle: &tauri::AppHandle<R>,
    session_id: &str,
    row: Option<&Session>,
    stopped_live_turn: bool,
) -> usize {
    if !deleted_session_was_stopped(row, stopped_live_turn) {
        return 0;
    }
    cancel_children_of_stopped_session(store, registry, app_handle, session_id)
}

/// Whether a session that is being deleted was stopped by the user, so
/// that the repo sessions it started are to be stopped with it:
///
/// - the delete's own cancel found a turn to stop, or the row had not
///   ended (queued, running, disconnected or paused). The delete is the
///   Stop, and is one for the same sessions a Stop is
///   ([`stop_live_session`](super::stop_live_session));
/// - or the row is `cancelled` with `interrupted`, which is how a user's
///   Stop ends one. That Stop's own task may not have read its list yet,
///   and after the delete it would find nothing.
///
/// A session that completed or failed by itself is neither, and keeps its
/// children, as it does when it is not deleted. So does one a quit ended
/// (`cancelled` with `app_quit`).
///
/// The second arm reads what a Stop left on the row, not the Stop itself,
/// and is inexact both ways. It takes a session the user stopped some time
/// ago, whose children a completed cascade has already dealt with, for one
/// just stopped: a child the user resumed by hand since then is cancelled
/// when the parent is deleted. And it misses a Stop that reached a turn at
/// the instant it finished, whose row reads `completed` or `error`.
pub(super) fn deleted_session_was_stopped(row: Option<&Session>, stopped_live_turn: bool) -> bool {
    stopped_live_turn
        || row.is_some_and(|row| match row.status {
            SessionStatus::Queued
            | SessionStatus::Running
            | SessionStatus::Disconnected
            | SessionStatus::Paused => true,
            SessionStatus::Cancelled => {
                row.completion_reason == Some(CompletionReason::Interrupted)
            }
            SessionStatus::Completed | SessionStatus::Error => false,
        })
}

/// Run `cancel` for each of `children`, and return how many it cancelled.
/// One that fails is logged and the rest are still cancelled.
fn cancel_each(
    parent_session_id: &str,
    children: &[String],
    cancel: impl Fn(&str) -> Result<(), String>,
) -> usize {
    children
        .iter()
        .filter(|child| match cancel(child) {
            Ok(()) => true,
            Err(e) => {
                log::warn!(
                    "Failed to cancel repo session {child} of stopped session \
                     {parent_session_id}: {e}"
                );
                false
            }
        })
        .count()
}

#[cfg(test)]
mod tests;
