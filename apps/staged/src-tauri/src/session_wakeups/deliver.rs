//! Delivering a wake-up: resume the waiting session with the wake-up message
//! as its next prompt, then remove the row.
//!
//! The steps are the ones a user's message to a stopped session takes
//! (`session_commands::continue_resume_gate`, then
//! `resume_claimed_session_for_store`), so a wake-up competes for the session
//! on the same terms as everything else that can start it: the status CAS in
//! the gate has one winner, and a wake-up that loses simply stays armed.
//!
//! One thing differs. A user's message claims any row that is not running;
//! a wake-up was decided on a snapshot, and claims only if that decision
//! still stands: the row still `completed`, and this arming still armed
//! (`session_commands::wakeup_resume_gate`). A run that ended stopped or
//! failed after the snapshot is then left for the next pass, which removes
//! the wake-up, and a "Stop waiting" that landed after the snapshot wins.
//!
//! The row is removed after the resume has been launched, not before. If the
//! process dies in between, the row is still armed and the wake-up is
//! delivered again after the turn it started; a second, redundant turn is
//! the price of never losing one.

use std::future::Future;
use std::sync::Arc;

use crate::session_commands::{wakeup_resume_gate, ClaimedResume, ContinueOutcome};
use crate::session_runner::SessionRegistry;
use crate::store::{Session, SessionWakeup, Store};

/// What became of a wake-up that was due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// The session is running a turn on the wake-up message; the row is
    /// gone.
    Delivered,
    /// Something else has the session, its branch is busy, or it is no
    /// longer idle with this wake-up armed. Whatever row is left is looked
    /// at again when the session's row next moves.
    Deferred(String),
    /// The session cannot be resumed at all (no agent conversation to load,
    /// or its working directory is gone). The row is removed: no later
    /// attempt would go differently.
    NotResumable(String),
    /// The resume was claimed and then failed to prepare or launch. The
    /// session's row records the error; the wake-up is removed with it, as
    /// for any session that failed.
    Failed(String),
    /// The claim itself could not be attempted (a store error). The row
    /// stays armed.
    Errored(String),
}

/// Deliver `wakeup` to `session`, the waiting session as the decision read
/// it, with `message` as the prompt.
///
/// `resume` finishes a claimed resume: in the app,
/// `session_commands::resume_claimed_session_for_store`. It is a parameter
/// because that function needs the real app handle, and so that tests can
/// see what was sent without an agent.
pub(crate) async fn deliver<R, Fut>(
    store: &Arc<Store>,
    registry: &Arc<SessionRegistry>,
    wakeup: &SessionWakeup,
    session: Session,
    message: String,
    resume: R,
) -> Delivery
where
    R: FnOnce(ClaimedResume, String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let claim = match wakeup_resume_gate(store, registry, session, wakeup.created_at) {
        Ok(Ok(claim)) => claim,
        Ok(Err(ContinueOutcome::NotResumable { reason })) => {
            remove(store, wakeup);
            return Delivery::NotResumable(reason);
        }
        Ok(Err(ContinueOutcome::Blocked { reason })) => return Delivery::Deferred(reason),
        // The gate returns nothing else; whatever it is, nothing was claimed.
        Ok(Err(other)) => return Delivery::Deferred(format!("{other:?}")),
        Err(e) => return Delivery::Errored(e),
    };
    let outcome = resume(claim, message).await;
    remove(store, wakeup);
    match outcome {
        Ok(()) => Delivery::Delivered,
        Err(e) => Delivery::Failed(e),
    }
}

/// Remove the arming that was acted on. A wake-up the session has armed
/// since (the woken turn can do so at once) has a later `created_at` and is
/// kept.
fn remove(store: &Store, wakeup: &SessionWakeup) {
    if let Err(e) = store.delete_session_wakeup_armed_at(&wakeup.session_id, wakeup.created_at) {
        // Left armed, the row is decided again on the next pass: delivered a
        // second time after the turn, or dropped with a session that failed.
        log::warn!(
            "[session_wakeups] could not remove the wake-up for session {}: {e}",
            wakeup.session_id
        );
    }
}
