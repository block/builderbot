//! Whether launch resume may still put a session the quit ended back to work.
//!
//! A repo session an app quit ended reads `cancelled` or `error` with reason
//! `app_quit`, which looks final and may not be: the launch offer lists it,
//! and if the user accepts, the row is resumed or goes back on its branch
//! queue. Something waiting for that session to end (the wake-up service,
//! `crate::session_wakeups`) must not take the quit's row as the end until
//! the offer covering it has been answered and the answer carried out.
//!
//! Three facts decide that, and they live in three places:
//!
//! - The handled marker ([`super::HANDLED_THROUGH_KEY`]) is the `updated_at`
//!   through which offers have been answered. It is a value in
//!   `preferences.json`, not in the database, and is written when an offer is
//!   answered, whichever answer it was. A quit-ended row newer than the
//!   marker is in an offer nobody has answered: this launch's, or the next
//!   launch's for a row another Staged process's quit ended after this
//!   process looked.
//! - [`LaunchResumeState`](super::LaunchResumeState) keeps this process's
//!   copy of the marker, moved on when its own offer is answered, so the
//!   answer counts even if the preferences file could not be saved.
//! - Answering records the marker first and restarts the chosen sessions
//!   afterwards, on a task of its own. Between the two a chosen row is still
//!   `app_quit` and no longer newer than the marker, so the state also keeps
//!   the ids of the sessions being restarted until that run is over.
//!
//! [`AnswerGate`] is those facts taken at one moment, so the question can be
//! asked of a row without touching the state or the file again.
//!
//! A fourth fact answers a narrower question: whether this process still has
//! an offer open. "Newer than the marker" is also true of a row no offer of
//! this process will ever cover (one the dead-owner sweep, or another Staged
//! process's quit, ended after this launch looked), and that row stays
//! undecided until the next launch. A wake-up's check-in exists to cover a
//! target that will not move by itself, so it is held back only for a row
//! whose answer is on its way here ([`AnswerGate::holds_check_in`]).

use std::collections::HashSet;

use crate::store::{CompletionReason, Session, SessionStatus};

/// The launch-resume facts as of one moment; see the module docs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AnswerGate {
    handled_through: i64,
    restarting: HashSet<String>,
    offer_pending: bool,
}

impl AnswerGate {
    pub(crate) fn new(handled_through: i64, restarting: impl IntoIterator<Item = String>) -> Self {
        Self {
            handled_through,
            restarting: restarting.into_iter().collect(),
            offer_pending: false,
        }
    }

    /// The gate of a process whose launch offer is still open (`true`):
    /// built and not yet answered.
    pub(crate) fn with_offer_pending(mut self, offer_pending: bool) -> Self {
        self.offer_pending = offer_pending;
        self
    }

    /// A gate with no offer outstanding: every quit-ended row has had its
    /// answer.
    #[cfg(test)]
    pub(crate) fn all_answered() -> Self {
        Self::new(i64::MAX, [])
    }

    /// Whether `session` is a repo session the quit ended that launch resume
    /// may still restart: its offer has not been answered, or the answer is
    /// being carried out.
    ///
    /// Only a branch session qualifies. Launch resume offers a row by its
    /// branch or its project note (`plan::classify_candidate`); a row with
    /// neither is internal and never offered, and a project session is not
    /// something a wake-up waits on. `sessions.branch_id` cascades from the
    /// branch, so a repo session whose branch is gone is gone with it.
    ///
    /// A row listed as `manual` (launch resume will not restart it) still
    /// waits for the answer: that keeps the rule to the marker alone, and
    /// costs only the time the offer stays open.
    pub(crate) fn awaits_answer(&self, session: &Session) -> bool {
        let quit_ended = matches!(
            session.status,
            SessionStatus::Cancelled | SessionStatus::Error
        ) && session.completion_reason == Some(CompletionReason::AppQuit);
        quit_ended
            && session.branch_id.is_some()
            && (session.updated_at > self.handled_through || self.restarting.contains(&session.id))
    }

    /// Whether a wake-up waiting on `session` should hold its check-in back:
    /// the session awaits an answer ([`Self::awaits_answer`]) and the answer
    /// is coming in this process, because its launch offer is still open or
    /// an answer is being carried out on the session.
    ///
    /// A check-in delivered then starts an agent turn before the user has
    /// said whether the sessions run again. The turn can learn nothing, and
    /// an agent that starts replacements for sessions the offer is about to
    /// restart does the work twice.
    ///
    /// A row that awaits an answer with no offer open here is not held. No
    /// answer is coming before the next launch, and the check-in is the one
    /// thing that releases a wake-up waiting on it.
    pub(crate) fn holds_check_in(&self, session: &Session) -> bool {
        self.awaits_answer(session) && (self.offer_pending || self.restarting.contains(&session.id))
    }
}
