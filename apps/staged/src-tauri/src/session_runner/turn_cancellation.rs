//! One turn's cancellation, held by something that can outlive the turn's
//! registry entry.
//!
//! The registry answers "has this session been cancelled, and why" for the
//! entry a session id has *now*
//! ([`SessionRegistry::cancellation_completion_reason`](super::SessionRegistry::cancellation_completion_reason)).
//! That is the right question for the turn's own runner, which removes the
//! entry itself, and the wrong one for anything the turn started that is
//! still going when the entry is gone: the answer turns to `None` when the
//! runner deregisters, and to a successor's when the session is resumed
//! under the same id.
//!
//! A [`TurnCancellation`] is the same record, shared with the entry rather
//! than looked up through it, so it goes on answering for the turn it was
//! taken from. The project MCP server holds one for the turn it serves: a
//! tool call that turn made can still be in flight after the turn has been
//! stopped and has ended (`mcp_http_server` lets a request already being
//! served finish), and has to know that the turn it belongs to was stopped
//! (`project_mcp::cancel::parent_stop_requested`).

use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use crate::store::CompletionReason;

/// The completion reason a cancel recorded for one registration, shared
/// between its registry entry and the [`TurnCancellation`]s taken from it.
/// Written only by the entry, under the registry lock.
pub(super) type CancellationReason = Arc<Mutex<Option<CompletionReason>>>;

/// A handle on one turn's cancellation: its token, and the reason a cancel
/// recorded for it. In memory only; nothing here is stored.
///
/// Taken from the registry for the caller's own registration
/// ([`SessionRegistry::turn_cancellation`](super::SessionRegistry::turn_cancellation)).
/// It reads what the entry was told and tells it nothing: cancelling stays
/// the registry's.
#[derive(Clone)]
pub(crate) struct TurnCancellation {
    token: CancellationToken,
    reason: CancellationReason,
}

impl TurnCancellation {
    pub(super) fn new(token: CancellationToken, reason: CancellationReason) -> Self {
        Self { token, reason }
    }

    /// A handle for a turn whose registry entry is not there to take one
    /// from: the token, and no reason, so
    /// [`user_stop_requested`](Self::user_stop_requested) says no. A turn
    /// holds its entry until it has ended, so this is not expected. The
    /// one thing that removes an entry it did not register is a start
    /// refused during shutdown, and a quit is not a Stop.
    pub(super) fn unregistered(token: CancellationToken) -> Self {
        Self::new(token, CancellationReason::default())
    }

    /// The turn's cancellation token, fired by any cancel of it.
    pub(crate) fn token(&self) -> &CancellationToken {
        &self.token
    }

    /// Whether the user stopped this turn: a cancel recorded `interrupted`
    /// for it, which is what [`SessionRegistry::cancel`](super::SessionRegistry::cancel)
    /// records for a Stop. A quit records a reason of its own, and so does
    /// a cancel made on a project session's account.
    ///
    /// True from the moment the Stop's `cancel` returns, and for as long as
    /// the handle is held: through the turn's terminal write, its
    /// deregistration, and a later turn of the same session, whose entry
    /// has a record of its own.
    pub(crate) fn user_stop_requested(&self) -> bool {
        *self.reason.lock().unwrap() == Some(CompletionReason::Interrupted)
    }
}

#[cfg(test)]
mod tests {
    use super::super::SessionRegistry;
    use super::*;

    /// The registry hands a handle to the registration that asks for its
    /// own, by epoch: not to one a successor has replaced under the same
    /// id, and not once the entry is gone.
    #[test]
    fn a_handle_is_taken_for_the_callers_own_registration_only() {
        let registry = SessionRegistry::new();
        let (_token, first) = registry.register("session");
        assert!(registry.turn_cancellation("session", first).is_some());
        assert!(registry.turn_cancellation("another", first).is_none());

        let (_token, second) = registry.register("session");
        assert!(registry.turn_cancellation("session", first).is_none());
        assert!(registry.turn_cancellation("session", second).is_some());

        registry.deregister("session", second);
        assert!(registry.turn_cancellation("session", second).is_none());
    }

    /// The handle reads the entry's own record: the token is the entry's,
    /// and a Stop the entry was registered with (carried from the pipeline
    /// handoff it replaced) is on the handle from the start.
    #[test]
    fn a_handle_shares_its_entrys_token_and_record() {
        let registry = SessionRegistry::new();
        let (token, epoch) = registry.register("session");
        let turn = registry.turn_cancellation("session", epoch).unwrap();
        assert!(!turn.token().is_cancelled());
        assert!(!turn.user_stop_requested());

        assert!(registry.cancel("session"));
        assert!(token.is_cancelled());
        assert!(turn.token().is_cancelled());
        assert!(turn.user_stop_requested());

        // The handoff: the entry above is replaced while it is still
        // live, and the Stop it accepted goes with the id.
        let (_token, successor) = registry.register("session");
        let handed_on = registry.turn_cancellation("session", successor).unwrap();
        assert!(handed_on.token().is_cancelled());
        assert!(handed_on.user_stop_requested());
    }

    /// A turn with no entry to take a handle from gets one with its token
    /// and no record: cancelled or not, it does not report a user's Stop.
    #[test]
    fn a_handle_without_an_entry_never_reports_a_stop() {
        let token = CancellationToken::new();
        let turn = TurnCancellation::unregistered(token.clone());
        assert!(!turn.user_stop_requested());

        token.cancel();
        assert!(turn.token().is_cancelled());
        assert!(!turn.user_stop_requested());
    }
}
