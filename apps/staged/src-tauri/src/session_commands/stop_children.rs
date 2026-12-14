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
//! live. Nothing else does. A project session whose turn ends by itself —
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
//! made, is cancelled by the tool: see
//! [`parent_stop_requested`](crate::project_mcp::cancel::parent_stop_requested).

use std::sync::Arc;

use crate::project_mcp::cancel::cancel_repo_session;
use crate::session_runner::SessionRegistry;
use crate::store::Store;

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
