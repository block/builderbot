//! Cancelling a repo session a project session started.
//!
//! One body, [`cancel_repo_session`], for both of the ways a repo session
//! is cancelled on its parent's account: the parent's own
//! `cancel_repo_session` tool call, and a user's Stop of the parent
//! (`session_commands::stop_children`), which cancels every repo session
//! the parent started that has not ended. Either way the child ends
//! `cancelled` with `completion_reason = project_session_interrupted`, and
//! what follows from the tool's cancel follows from the Stop's: a queued
//! row gives up its place and its branch's queue moves on, a running turn
//! is ended by its own runner, which is what lets go of its worktree and
//! its remote agent, a paused one is taken from the rate-limit scheduler,
//! and the artifact stub the session was started with stays with its row.
//!
//! Generic over the runtime, so it is driven here under the mock one. The
//! MCP handler holds the app's own handle and cannot be.

use crate::session_runner::{SessionRegistry, TurnCancellation};
use crate::store::{CompletionReason, SessionStatus, Store};

/// Cancel the repo session `session_id`, whatever it is doing: waiting on
/// its branch's queue, running, running where Staged has lost touch with
/// it, or parked for an automatic resume. A session that has ended is left
/// as it ended.
///
/// Synchronous store writes and registry calls; nothing here waits on
/// anything async.
pub(crate) fn cancel_repo_session<R: tauri::Runtime>(
    store: &Store,
    registry: &SessionRegistry,
    app_handle: &tauri::AppHandle<R>,
    session_id: &str,
) -> Result<(), String> {
    // Atomically try to cancel from queued state first. If the session
    // was already picked up by the drain loop (transitioned to running),
    // this returns false and we fall through to the running-cancel path.
    //
    // An independent commit session that has implemented and is waiting to
    // land its commits is `queued` too, and is cancelled here.
    let was_queued = store
        .transition_from_queued(
            session_id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::ProjectSessionInterrupted),
        )
        .map_err(|e| format!("Error cancelling repo session: {e}"))?;

    if was_queued {
        // Successfully cancelled from queued state. Drain the next
        // queued session for this branch so it can start.
        if let Ok(Some(branch_id)) = store.get_branch_id_for_session(session_id) {
            crate::web_server::emit_to_all(
                app_handle,
                "session-status-changed",
                crate::session_runner::SessionStatusEvent {
                    session_id: session_id.to_string(),
                    status: "cancelled".to_string(),
                    error_message: None,
                    completion_reason: Some(
                        CompletionReason::ProjectSessionInterrupted
                            .as_str()
                            .to_string(),
                    ),
                    rate_limit_resets_at: None,
                    rate_limit_kind: None,
                    branch_id: Some(branch_id.clone()),
                    project_id: store.get_project_id_for_session(session_id).ok().flatten(),
                    session_type: None,
                    dependency_skipped: false,
                },
            );
            crate::session_queue::kick(
                app_handle,
                &branch_id,
                crate::session_queue::KickSource::Mcp,
            );
        }
        return Ok(());
    }

    // Session is running (or already terminal). Ask the runner to cancel.
    //
    // There is a startup race: a queued session becomes `running` in the
    // DB (so `transition_from_queued` returns false above) a moment before
    // `start_session` registers its cancellation token. In that window the
    // registry doesn't yet know about the session and the immediate cancel
    // attempt returns false, which would silently drop the cancellation.
    let cancelled = registry
        .cancel_with_completion_reason(session_id, CompletionReason::ProjectSessionInterrupted);
    // If the immediate cancel found nothing but the DB still records the
    // session as running, we're in that startup window. Defer the
    // cancellation so `start_session` applies it the instant it registers
    // its token, guaranteeing the cancellation lands however long startup
    // takes instead of racing a fixed-delay retry that a slow remote
    // startup could outlast. The DB gate keeps an already-terminal
    // session from leaving a stale pending entry behind.
    if !cancelled {
        match store.get_session(session_id) {
            Ok(Some(session)) if session.status == SessionStatus::Running => {
                registry.cancel_or_defer(session_id, CompletionReason::ProjectSessionInterrupted);
            }
            // A Blox session no runner owns: the reconcile service
            // cancels its remote turn and ends the row.
            Ok(Some(session)) if session.status == SessionStatus::Disconnected => {
                if let Some(reconciler) = crate::session_runner::reconcile::active() {
                    reconciler
                        .request_stop(session_id, CompletionReason::ProjectSessionInterrupted);
                }
            }
            // A paused session is parked for automatic resume, on a
            // provider limit or, with `rate_limit_kind = "network"`,
            // on a prompt that failed on the network. Either kind has
            // no runner and no token: the store write is the whole
            // cancel. It drops `completion_reason = rate_limited`,
            // which both kinds carry, so the rate-limit scheduler
            // never resumes the child and a network pause never
            // probes with it, and settles the work queued behind it,
            // as a Stop in the UI does.
            Ok(Some(session)) if session.status == SessionStatus::Paused => {
                crate::session_commands::cancel_session_without_runner(
                    store,
                    app_handle,
                    session_id,
                    CompletionReason::ProjectSessionInterrupted,
                    crate::session_queue::KickSource::Mcp,
                );
            }
            Ok(_) => {}
            Err(e) => return Err(format!("Error cancelling repo session: {e}")),
        }
    }
    Ok(())
}

/// Whether the user has stopped the project session's turn that `turn` is
/// the cancellation of: the turn the calling tool was served for.
///
/// A Stop of a project session cancels the repo sessions it has started
/// (`session_commands::stop_children`), from a list read once, just after
/// the Stop. The turn is not over at that point. Its agent is being told
/// to stop, and a tool call it made a moment earlier is still being
/// served: a `start_repo_session` that writes its row after that list was
/// read, or a `continue_repo_session` that restarts a session the list had
/// as ended. The tools ask this once they have done either, and cancel
/// what they just started. The Stop is recorded for the turn before the
/// list is read, so a session too late for the list is asked about after
/// the record is there.
///
/// The question is put to the turn, not to the registry's entry for the
/// project session's id, because the call can outlive that entry. The
/// stopped turn's runner removes it right after its terminal write, and
/// stopping the turn's MCP server lets a request already being served
/// finish: a `start_repo_session` still resolving its target or waiting on
/// the store at that point writes its row with no entry left to read, and
/// if the user has resumed the project session by then, the entry under
/// its id is the new turn's, which no one has stopped. A
/// [`TurnCancellation`] is the stopped turn's own record and says the same
/// through both.
///
/// Only a user's Stop, which the registry records as `interrupted`. A quit
/// cancels the turn with a reason of its own, and does not stop the repo
/// sessions on the project session's account.
///
/// Not answered here: a Stop of a project session that has no turn running,
/// whose row was paused or queued and is ended by the store, while a tool
/// call from its previous turn is still being served. That turn ended by
/// itself, so its record holds no Stop.
pub(crate) fn parent_stop_requested(turn: &TurnCancellation) -> bool {
    turn.user_stop_requested()
}

#[cfg(test)]
pub(crate) mod tests;
