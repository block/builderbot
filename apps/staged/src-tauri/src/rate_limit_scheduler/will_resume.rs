//! Whether a paused session will be resumed by the scheduler.
//!
//! One answer, read from the retry bookkeeping, for everything that tells a
//! person or an agent what a paused session will do: the scheduler's own
//! tick, the "Resume now" label in the app (`Session::will_auto_resume` and
//! the timeline and project-note fields copied from it), and the project
//! tool's `wait_for_repo_session` reply.

use super::{auto_recovery_from_metadata, RateLimitAutoRecovery};
use crate::store::{CompletionReason, SessionStatus};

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

#[cfg(test)]
mod tests;
