//! Deleting the row of a session that is landing its commits right now.
//!
//! A `running` row in the integrating phase is what holds its branch's
//! worktree: every gate that starts something there reads the rows. The
//! run behind it is in the middle of a cherry-pick in that worktree, or has
//! a snapshot pinned that it has yet to restore from. Deleting the row
//! under it would let the branch's next session start in a worktree that
//! is about to be reset.
//!
//! So a delete of such a row stops the run and waits for it to settle
//! first. The run puts the worktree back and writes its own end, as it
//! does for any Stop, and the row goes only after that. Nothing is stored
//! for this: the row stays the one holder of the branch while the run is
//! there.

use std::time::{Duration, Instant};

use crate::session_commands::branch_session_launch_lock_for;
use crate::session_runner::SessionRegistry;
use crate::store::{CompletionReason, IndependentPhase, Session, SessionStatus, Store};

/// How long a delete waits for a stopped integration to put the branch's
/// worktree back. Stopping the agent and the restore both take seconds
/// when the worktree is large or its index is locked.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Run `delete`, which deletes `session_id`'s row, once no run in this
/// process is landing that session's commits.
///
/// A row that is not a live integration is deleted at once. For one that
/// is, the run is stopped and waited for, and the delete is refused if it
/// has not settled in time: the row is left as it is, still holding the
/// branch, and nothing was deleted.
///
/// `delete` runs under the branch's launch lock, which a claim takes to
/// start a landing, so a session cannot begin to land between the check
/// and the delete.
///
/// The commits kept for the session have their time counted again just
/// before `delete` runs ([`super::renew_kept_refs_before_delete`]), while
/// the row still keeps them, so that every delete that comes through here
/// leaves refs the launch sweep will not take in the moment after.
pub(crate) fn delete_once_integration_has_settled<T>(
    store: &Store,
    registry: &SessionRegistry,
    session_id: &str,
    delete: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    delete_once_integration_has_settled_within(store, registry, session_id, SETTLE_TIMEOUT, delete)
}

/// [`delete_once_integration_has_settled`] with how long to wait.
pub(crate) fn delete_once_integration_has_settled_within<T>(
    store: &Store,
    registry: &SessionRegistry,
    session_id: &str,
    timeout: Duration,
    delete: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let branch_id = store
            .get_branch_id_for_session(session_id)
            .map_err(|e| e.to_string())?;
        let lock = branch_id.as_deref().map(branch_session_launch_lock_for);
        let guard = lock
            .as_ref()
            .map(|lock| lock.lock().unwrap_or_else(|p| p.into_inner()));
        let session = store.get_session(session_id).map_err(|e| e.to_string())?;
        if !is_live_integration(session.as_ref(), registry) {
            if let Some(session) = session.as_ref() {
                super::renew_kept_refs_before_delete(store, session);
            }
            return delete();
        }
        drop(guard);

        // The same Stop a user's would be. One that arrives before the run
        // has registered is applied when it does.
        registry.cancel_or_defer(session_id, CompletionReason::Interrupted);
        let left = deadline.saturating_duration_since(Instant::now());
        if !registry.wait_until_released(&[session_id.to_string()], left) {
            return Err(format!(
                "Session {session_id} is landing its commits and has not finished putting the \
                 branch's worktree back, so it was not deleted. Try again in a moment."
            ));
        }
        log::info!("Session {session_id}: its integration settled before its row is deleted");
    }
}

/// Whether a run of this process holds the branch's worktree for
/// `session_id`'s integration: the row is `running` in the integrating
/// phase and something here owns it.
fn is_live_integration(session: Option<&Session>, registry: &SessionRegistry) -> bool {
    session.is_some_and(|session| {
        session.status == SessionStatus::Running
            && session.independent_phase == Some(IndependentPhase::Integrating)
            && registry.is_live(&session.id)
    })
}
