//! Whether a paused session will be resumed by the scheduler.
//!
//! One answer, read from the retry bookkeeping, for everything that tells a
//! person or an agent what a paused session will do: the scheduler's own
//! tick, the "Resume now" label in the app (`Session::will_auto_resume` and
//! the timeline and project-note fields copied from it), and the project
//! tool's `wait_for_repo_session` reply.

use super::resume_blocker::MISSING_AGENT_SESSION_REASON;
use super::{auto_recovery_from_metadata, RateLimitAutoRecovery};
use crate::store::{CompletionReason, Session, SessionStatus};

/// Why the scheduler will not resume a paused session, for whoever decides
/// what to do with it: the project tool tells a parent agent
/// (`manual_resume_reason` in a repo session's payload).
///
/// The cases differ in what a resume risks. Only the first is one the
/// scheduler held back for safety.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManualResumeReason {
    /// The turn stopped with a tool call that may have been running, and
    /// nothing records what became of it.
    ToolCallMayHaveBeenRunning,
    /// The session has no agent session to reload.
    NoAgentSession,
    /// The scheduler retried and stopped: the attempt cap, the 24 hour
    /// window, or the network gate's probe limit. The blocker is checked
    /// before any of these (`build_recovery_state_on`), so it found no tool
    /// call of the stopped turn that may have been running. That is what
    /// was checked, and not that nothing was running.
    GaveUpRetrying,
}

impl ManualResumeReason {
    /// The value the project tool reports.
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::ToolCallMayHaveBeenRunning => "tool_call_may_have_been_running",
            Self::NoAgentSession => "no_agent_session",
            Self::GaveUpRetrying => "gave_up_retrying",
        }
    }
}

impl RateLimitAutoRecovery {
    /// Whether the scheduler still means to resume the row this bookkeeping
    /// belongs to.
    ///
    /// It does not once the row is marked manual-only (a tool call that may
    /// have been running, no agent session to reload) or was given up on (the
    /// attempt cap, the 24 hour window, the probe limit). Every state it
    /// will resume carries a retry time; one without could never come due.
    pub(super) fn resume_is_coming(&self) -> bool {
        !self.unsafe_to_auto_resume && self.gave_up_at.is_none() && self.next_retry_at.is_some()
    }

    /// Why no resume is coming, when the bookkeeping says. `None` when one
    /// is coming, and for a state with neither flag and no retry time, which
    /// the scheduler never writes.
    ///
    /// A manual-only row whose reason is not one of the scheduler's own is
    /// read as the unsafe case: it was held back, and by something this
    /// build does not know.
    fn manual_resume_reason(&self) -> Option<ManualResumeReason> {
        if self.unsafe_to_auto_resume {
            return Some(match self.reason.as_deref() {
                Some(MISSING_AGENT_SESSION_REASON) => ManualResumeReason::NoAgentSession,
                _ => ManualResumeReason::ToolCallMayHaveBeenRunning,
            });
        }
        self.gave_up_at
            .is_some()
            .then_some(ManualResumeReason::GaveUpRetrying)
    }
}

/// Whether Staged will resume a session with these row values by itself.
///
/// True only for a session paused on a provider limit or a network failure
/// whose stored bookkeeping says a resume is coming. A paused row always has
/// its bookkeeping (the pause writes both at once), so a row without any
/// promises nothing.
///
/// "Coming" is not "soon": a network pause waits for the connection, and a
/// row on a busy branch waits for the branch.
pub(crate) fn will_auto_resume(
    status: &SessionStatus,
    completion_reason: Option<&CompletionReason>,
    provider_metadata: Option<&serde_json::Value>,
) -> bool {
    *status == SessionStatus::Paused
        && completion_reason == Some(&CompletionReason::RateLimited)
        && auto_recovery_from_metadata(provider_metadata)
            .is_some_and(|state| state.resume_is_coming())
}

/// Why Staged will not resume `session` by itself: the other half of
/// [`will_auto_resume`], read from the same bookkeeping.
///
/// `None` for a session that will be resumed or is not paused, and for a
/// paused row with no bookkeeping yet. The scheduler writes that on its next
/// tick, so such a row is undecided, not left for a person.
pub(crate) fn manual_resume_reason(session: &Session) -> Option<ManualResumeReason> {
    if session.status != SessionStatus::Paused
        || session.completion_reason != Some(CompletionReason::RateLimited)
    {
        return None;
    }
    auto_recovery_from_metadata(session.provider_metadata.as_ref())?.manual_resume_reason()
}

#[cfg(test)]
mod tests;
