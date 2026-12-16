//! Delivering a wake-up: claim the waiting session, which removes the row,
//! and resume it with the wake-up message as its next prompt.
//!
//! The steps are the ones a user's message to a stopped session takes
//! (`session_commands::continue_resume_gate`, then
//! `resume_claimed_session_for_store`), so a wake-up competes for the session
//! on the same terms as everything else that can start it: the status CAS in
//! the gate has one winner, and a wake-up that loses simply stays armed.
//!
//! One thing differs. A user's message claims any row that is not running;
//! a wake-up was decided on a snapshot, and claims only if that decision
//! still stands (`session_commands::wakeup_resume_gate`): the row still
//! `completed`, this arming still armed, and the decision itself, made
//! again on the rows as the claim finds them, still to deliver for the
//! same reason. A run that ended stopped or failed after the snapshot is
//! then left for the next pass, which removes the wake-up; a "Stop
//! waiting" that landed after the snapshot wins; and so does a message the
//! user sent the session after it, which a wake-up waits behind, and a
//! check-in that was moved on. The second decision and the claim are one
//! store transaction, so nothing lands between them.
//!
//! The row is removed by the claim, in the claim's transaction
//! (`Store::transition_to_running_for_wakeup`), and not after the resume has
//! been launched, as it once was. Removed afterwards, the row outlived the
//! claim by however long its delete waited in the background lane, and that
//! is the lane that backs up under load. A woken turn that ended in that
//! time ended with its own, spent wake-up still armed. It was read as a turn
//! that ends waiting, so the session was never recorded as finished
//! (`sessions.finished_at`, migration 0060), and a pass that came by found
//! an idle session with a due wake-up and woke it a second time.
//!
//! What removing it at the claim costs: if this process dies after the claim
//! and before the resume has started the turn, the wake-up is gone and its
//! message was never sent. The row used to survive that and be delivered
//! after the session's next turn. The session is not left stranded: it is
//! `running` under a dead process, which the dead-owner recovery ends as an
//! app quit does, and launch resume offers to restart it. But the turn it
//! then runs is not told that the sessions it waited on have ended, and has
//! to look for itself.
//!
//! A wake-up that is given up on, because its session cannot be resumed at
//! all, is removed with no turn to follow. The turn that armed it was the
//! session's last, so that removal records the session as finished
//! (`Store::give_up_session_wakeup_armed_at`).

use std::future::Future;
use std::sync::Arc;

use crate::session_commands::{wakeup_resume_gate, ClaimedResume, ContinueOutcome};
use crate::session_runner::SessionRegistry;
use crate::store::{store_blocking_background, Session, SessionWakeup, Store, WakeupSnapshot};

/// What became of a wake-up that was due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// The session is running a turn on the wake-up message; the row went
    /// with the claim.
    Delivered,
    /// Something else has the session, its branch is busy, or it is no
    /// longer idle with this wake-up armed and due. Whatever row is left is
    /// looked at again by the next pass.
    Deferred(String),
    /// The session cannot be resumed at all (no agent conversation to load,
    /// or its working directory is gone). The row is removed: no later
    /// attempt would go differently. The session's last turn is then its
    /// finish, and is recorded as one.
    NotResumable(String),
    /// The resume was claimed and then failed to prepare or launch. The
    /// session's row records the error; the wake-up went with the claim, as
    /// it goes for any session that failed.
    Failed(String),
    /// The claim itself could not be attempted (a store error). The row
    /// stays armed.
    Errored(String),
}

/// Deliver `wakeup` to `session`, the waiting session as the decision read
/// it, with `message` as the prompt.
///
/// `still_due` is the decision asked again: given the wake-up's snapshot as
/// the claim reads it, whether it is still to be delivered
/// (`pass::Due::still`). A claim it refuses is [`Delivery::Deferred`]. It
/// runs with the store's write connection held, so it must not call the
/// store.
///
/// `resume` finishes a claimed resume: in the app,
/// `session_commands::resume_claimed_session_for_store`. It is a parameter
/// because that function needs the real app handle, and so that tests can
/// see what was sent without an agent.
///
/// The claim, and a removal made apart from it, are store work for a pass,
/// which nobody is waiting on: each runs on the blocking pool in the
/// background lane. What `resume` does is its own.
pub(crate) async fn deliver<R, Fut>(
    store: &Arc<Store>,
    registry: &Arc<SessionRegistry>,
    wakeup: &SessionWakeup,
    session: Session,
    message: String,
    still_due: impl Fn(&WakeupSnapshot) -> bool + Send + 'static,
    resume: R,
) -> Delivery
where
    R: FnOnce(ClaimedResume, String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let claimed = {
        let store = Arc::clone(store);
        let registry = Arc::clone(registry);
        let armed_at = wakeup.created_at;
        store_blocking_background(move || {
            wakeup_resume_gate(&store, &registry, session, armed_at, still_due)
        })
        .await
    };
    let claim = match claimed {
        Ok(Ok(Ok(claim))) => claim,
        Ok(Ok(Err(ContinueOutcome::NotResumable { reason }))) => {
            remove(store, wakeup, Removal::GivenUp).await;
            return Delivery::NotResumable(reason);
        }
        Ok(Ok(Err(ContinueOutcome::Blocked { reason }))) => return Delivery::Deferred(reason),
        // The gate returns nothing else; whatever it is, nothing was claimed.
        Ok(Ok(Err(other))) => return Delivery::Deferred(format!("{other:?}")),
        Ok(Err(e)) => return Delivery::Errored(e),
        // The claim did not run to its end, so what it changed is not
        // known. A row it did claim is `running` with nothing to run it,
        // which the stranded-session sweep ends.
        Err(e) => return Delivery::Errored(format!("the claim did not finish: {e}")),
    };
    let outcome = resume(claim, message).await;
    // The wake-up's own claim removed the row. One claim is not the
    // wake-up's own: a landed independent commit session is claimed to
    // start its implementation over (`Store::claim_independent_session_restart`),
    // and that write leaves the row where it is.
    remove(store, wakeup, Removal::Spent).await;
    match outcome {
        Ok(()) => Delivery::Delivered,
        Err(e) => Delivery::Failed(e),
    }
}

/// Why a delivery removes a wake-up apart from the claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Removal {
    /// It was acted on: the session was claimed and its resume attempted.
    /// What became of that turn is the session's own to record.
    Spent,
    /// Nothing will ever wake the session. The turn that armed the wake-up
    /// was its last, and the removal records it as finished.
    GivenUp,
}

/// Remove the arming that was acted on or given up on. A wake-up the session
/// has armed since (the woken turn can do so at once) has a later
/// `created_at` and is kept.
async fn remove(store: &Arc<Store>, wakeup: &SessionWakeup, removal: Removal) {
    let session_id = wakeup.session_id.clone();
    let armed_at = wakeup.created_at;
    let removed = {
        let store = Arc::clone(store);
        let session_id = session_id.clone();
        store_blocking_background(move || match removal {
            Removal::Spent => store.delete_session_wakeup_armed_at(&session_id, armed_at),
            Removal::GivenUp => store.give_up_session_wakeup_armed_at(&session_id, armed_at),
        })
        .await
    };
    // Left armed, the row is decided again on the next pass, which reaches
    // the same end: a session that cannot be resumed is given up on again,
    // and a restarted one is woken once its turn is over.
    match removed {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => log::warn!(
            "[session_wakeups] could not remove the wake-up for session {session_id}: {e}"
        ),
        Err(e) => log::warn!(
            "[session_wakeups] the wake-up for session {session_id} was not removed: {e}"
        ),
    }
}
