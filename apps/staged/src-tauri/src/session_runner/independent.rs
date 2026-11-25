//! The end of an independent commit session's implementation turn.
//!
//! An independent commit session implements in a side worktree of its own
//! (see [`crate::store::IndependentPhase`]). What its turn leaves there is
//! not on the branch, so the turn ends differently from a serial commit
//! session's:
//!
//! - **Nothing is recorded on the session's `commits` row.** That row means
//!   a commit on the branch, and landing the side worktree's commits gives
//!   them new SHAs. The runner skips commit detection for the turn
//!   (`TurnArtifactHooks::Implementation`).
//! - **A turn that left commits parks the session** instead of completing
//!   it: the row goes back on its branch's queue, `queued` in the
//!   awaiting-integration phase, in the place its start time gives it
//!   ([`park_for_integration`]). The branch is told and kicked
//!   ([`announce_parked`]): the session's parallel slot is free for a queued
//!   implementation, and the branch has a row to land.
//! - **A turn that left none completes the session** like a serial one that
//!   made no commit. The pending `commits` row stays without a SHA.
//! - **Unless the session had landed before.** One that was continued
//!   after its commits landed is implementing again, in a worktree made
//!   again at the branch's tip (`session_commands::restart`). A turn of
//!   that round which leaves nothing there, no commit and no uncommitted
//!   change, puts the session back in the integrated phase
//!   ([`return_to_integrated`]): all it has made is on the branch, so it
//!   does not keep a worktree, or count as unlanded work, for a question
//!   it answered.
//!
//! Whether a session is implementing is read off its row when the turn
//! ends, not carried in the run's config, so every way a turn can start
//! (a fresh start, Continue, a queued follow-up, a rate-limit auto-resume,
//! a launch resume) ends the same way.

use std::path::Path;

use crate::store::{IndependentPhase, Session, Store};

/// What a completed implementation turn left in the session's side
/// worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ImplementationTurnEnd {
    /// The worktree's `HEAD` has moved off the session's base: there are
    /// commits to land, so the session waits for its branch.
    ReadyToIntegrate,
    /// `HEAD` is still the base, or cannot be told from it: there is
    /// nothing to land, so the session completes.
    NothingToLand,
}

/// The session's row if it is an independent commit session that is still
/// implementing, read as its turn ends.
///
/// A row that cannot be read counts as not implementing, like every other
/// store read the post-completion hooks make: the terminal write that
/// follows would fail the same way.
pub(super) fn implementing_session(store: &Store, session_id: &str) -> Option<Session> {
    match store.get_session(session_id) {
        Ok(session) => {
            session.filter(|s| s.independent_phase == Some(IndependentPhase::Implementing))
        }
        Err(e) => {
            log::error!("Session {session_id}: could not read its independent phase: {e}");
            None
        }
    }
}

/// What the implementation turn of `session` left in `working_dir`, the
/// directory in its side worktree the agent ran in.
///
/// The comparison is with the base the worktree was created at
/// (`independent_base_sha`), not with the `HEAD` the turn started from: a
/// session that committed, was stopped, and was then continued has commits
/// to land even when its last turn added none.
///
/// A worktree whose `HEAD` cannot be read (removed by hand, say) and a
/// session with no base recorded have nothing that could be landed.
pub(super) fn implementation_turn_end(
    session: &Session,
    working_dir: &Path,
) -> ImplementationTurnEnd {
    let Some(base_sha) = session.independent_base_sha.as_deref() else {
        log::warn!(
            "Session {}: implementing with no base commit recorded; nothing to integrate",
            session.id
        );
        return ImplementationTurnEnd::NothingToLand;
    };
    match crate::git::get_head_sha(working_dir) {
        Ok(head) if head != base_sha => {
            log::info!(
                "Session {}: implementation left commits ({} → {})",
                session.id,
                &base_sha[..7.min(base_sha.len())],
                &head[..7.min(head.len())]
            );
            ImplementationTurnEnd::ReadyToIntegrate
        }
        Ok(_) => {
            log::info!(
                "Session {}: implementation ended with no new commit",
                session.id
            );
            ImplementationTurnEnd::NothingToLand
        }
        Err(e) => {
            log::warn!(
                "Session {}: could not read HEAD of its side worktree at {}: {e}",
                session.id,
                working_dir.display()
            );
            ImplementationTurnEnd::NothingToLand
        }
    }
}

/// Whether a turn that ended as `status` parks its session for integration
/// instead of ending it.
///
/// Only a turn that completed with commits to land does. A Stop is the
/// other condition, by the rule a queued follow-up message is held to (see
/// `queued_follow_up_should_start`): a turn that had already finished keeps
/// its `completed` when a Stop lands on it, and the Stop still means that
/// no further work starts. Landing is further work, so the session stays
/// completed in the implementing phase with its commits in the side
/// worktree, and parks at the end of its next turn.
pub(super) fn parks_for_integration(
    turn_end: Option<ImplementationTurnEnd>,
    status: &str,
    cancel_requested: bool,
) -> bool {
    turn_end == Some(ImplementationTurnEnd::ReadyToIntegrate)
        && status == crate::store::SessionStatus::Completed.as_str()
        && !cancel_requested
}

/// Whether a turn that ended as `status`, having left `turn_end` in the
/// side worktree at `working_dir`, left nothing there at all: no commit to
/// land and no uncommitted change.
///
/// What [`return_to_integrated`] is asked after. A Stop keeps the session
/// as it is, as it does for a park (see [`parks_for_integration`]), and so
/// does a worktree that cannot be read: only one that is known to hold
/// nothing is given up.
pub(super) fn left_nothing_behind(
    turn_end: Option<ImplementationTurnEnd>,
    status: &str,
    cancel_requested: bool,
    session: &Session,
    working_dir: &Path,
) -> bool {
    if turn_end != Some(ImplementationTurnEnd::NothingToLand)
        || status != crate::store::SessionStatus::Completed.as_str()
        || cancel_requested
        // `NothingToLand` is also the answer for a worktree with no base.
        || session.independent_base_sha.is_none()
    {
        return false;
    }
    match crate::git::list_uncommitted_paths(working_dir) {
        Ok(paths) => paths.is_empty(),
        Err(e) => {
            log::warn!(
                "Session {}: could not read the state of its side worktree at {}: {e}",
                session.id,
                working_dir.display()
            );
            false
        }
    }
}

/// Put a session that had landed, was continued, and left nothing in its
/// new side worktree back in the integrated phase, ahead of the turn's
/// terminal write.
///
/// The row stays `running` for that write, as it does when an integration
/// marks it landed. With the phase back, the end of the run removes the
/// side worktree, and the next Continue starts the session over at the
/// branch's tip as it is then.
///
/// `false` for a session on its first round, whose commit has never
/// landed: it stays implementing, with its worktree, as before.
pub(super) fn return_to_integrated(store: &Store, session_id: &str) -> bool {
    match store.return_independent_session_to_integrated(session_id) {
        Ok(true) => {
            log::info!(
                "Session {session_id}: its continued round left nothing to land; it is a \
                 landed session again"
            );
            true
        }
        Ok(false) => false,
        Err(e) => {
            log::warn!("Session {session_id}: could not return it to the integrated phase: {e}");
            false
        }
    }
}

/// Put a session whose implementation turn ended with commits back on its
/// branch's queue, to wait for its turn to integrate.
///
/// This is the turn's terminal write, in place of `transition_from_running`.
/// Like that write it is a compare-and-set on the `running` row: `false`
/// means something else ended the row first (a Stop's fallback write, a
/// delete) and owns its state.
pub(super) fn park_for_integration(store: &Store, session_id: &str) -> bool {
    match store.park_independent_session_for_integration(session_id) {
        Ok(true) => {
            log::info!("Session {session_id}: implementation finished; waiting to integrate");
            true
        }
        Ok(false) => {
            log::info!(
                "Session {session_id}: implementation finished, but the row had already left \
                 `running`; not parking it"
            );
            false
        }
        Err(e) => {
            log::warn!("Failed to park session {session_id} for integration: {e}");
            false
        }
    }
}

/// Tell every client a session went back on its branch's queue, and kick
/// the branch.
///
/// The kick is the one a terminal state would have sent. Parking frees the
/// session's parallel slot, which only a drain refills, and it puts a row
/// on the queue that a drain has to reach.
///
/// Called once the run's registry entry is gone, so a drain that claims the
/// parked row at once registers the next turn under a free id.
pub(super) fn announce_parked<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    session_id: &str,
    branch_id: Option<String>,
    project_id: Option<String>,
) {
    crate::web_server::emit_to_all(
        app_handle,
        "session-status-changed",
        super::SessionStatusEvent {
            session_id: session_id.to_string(),
            status: crate::store::SessionStatus::Queued.as_str().to_string(),
            error_message: None,
            completion_reason: None,
            rate_limit_resets_at: None,
            rate_limit_kind: None,
            branch_id: branch_id.clone(),
            project_id,
            session_type: Some("commit".to_string()),
            dependency_skipped: false,
        },
    );
    if let Some(branch_id) = branch_id {
        crate::session_queue::kick(
            app_handle,
            &branch_id,
            crate::session_queue::KickSource::IndependentParked,
        );
    }
}

#[cfg(test)]
mod tests;
