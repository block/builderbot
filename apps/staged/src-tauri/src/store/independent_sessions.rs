//! Phase transitions for independent commit sessions.
//!
//! An independent commit session implements its change in a private side
//! worktree, in parallel with the branch's other work. It then joins the
//! branch's serial queue and applies its commits to the branch's own
//! worktree when its turn comes. [`IndependentPhase`] says which part of
//! that life a session is in; a session with no phase is a serial one, and
//! no write here ever matches it.
//!
//! Each write is a single compare-and-set `UPDATE`: it names the phase (and,
//! where the status moves too, the status) the caller believes the row is
//! in, and returns `false` without writing when the row is somewhere else.
//! A caller that loses a race (a Stop that cancelled the row first, another
//! claim) learns so from the return value.
//!
//! ```text
//! implementing ──park──▶ awaiting_integration ──claim──▶ integrating ──mark──▶ integrated
//!       ▲                         ▲                           │                    │
//!       │                         └───── return, requeue ─────┘                    │
//!       └──────────────────────────────── restart ─────────────────────────────────┘
//! ```
//!
//! A session that is stopped or fails keeps its phase, so no write here
//! handles those: they go through the ordinary status writers in
//! `sessions.rs`.
//!
//! Like every write that moves a row into or out of `running`, the ones
//! here that change the status restamp `updated_at`, which the
//! stranded-session sweep's compare-and-swap relies on. The phase-only
//! writes restamp it as well, because a phase change is a lifecycle change.
//! Only the base commit is bookkeeping and leaves it alone. None of them
//! touches `created_at`: the branch drain orders queued rows by it, and a
//! session returning to the queue keeps the place it had when it was
//! started.

use rusqlite::params;

use super::models::IndependentPhase;
use super::{now_timestamp, Store, StoreError};

impl Store {
    /// Record the commit an independent session's side worktree was created
    /// at, while the session is still [`IndependentPhase::Implementing`].
    ///
    /// Returns `false` if the session is in another phase, is a serial
    /// session, or does not exist.
    ///
    /// Leaves `updated_at` alone, like [`Self::set_session_pre_head_sha`].
    pub fn set_session_independent_base_sha(
        &self,
        id: &str,
        base_sha: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions SET independent_base_sha = ?1
             WHERE id = ?2 AND independent_phase = ?3",
            params![base_sha, id, IndependentPhase::Implementing.as_str()],
        )?;
        Ok(rows > 0)
    }

    /// Park a session whose implementation turn ended with commits: move it
    /// from `running` in [`IndependentPhase::Implementing`] to `queued` in
    /// [`IndependentPhase::AwaitingIntegration`], back on its branch's queue.
    ///
    /// The owner, error and reason are cleared, as for any queued row. The
    /// agent's session id is kept, because the queue resumes that
    /// conversation when the row reaches the head.
    ///
    /// Returns `false` if the row is not `running` in the implementing
    /// phase: it was stopped first, or is not an independent session.
    pub fn park_independent_session_for_integration(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions
             SET status = 'queued', independent_phase = ?1, owner_pid = NULL,
                 error_message = NULL, completion_reason = NULL,
                 rate_limit_resets_at = NULL, rate_limit_kind = NULL, updated_at = ?2
             WHERE id = ?3 AND status = 'running' AND independent_phase = ?4",
            params![
                IndependentPhase::AwaitingIntegration.as_str(),
                now_timestamp(),
                id,
                IndependentPhase::Implementing.as_str(),
            ],
        )?;
        Ok(rows > 0)
    }

    /// Claim a session that is waiting to integrate, for this process: move
    /// it from `queued` in [`IndependentPhase::AwaitingIntegration`] to
    /// `running` in [`IndependentPhase::Integrating`].
    ///
    /// This is [`Self::transition_queued_to_running`] with the phase moved in
    /// the same write, so a claimed row is never seen `running` in the
    /// waiting phase. It resets the same fields that claim does.
    ///
    /// Returns `false` if the row is not `queued` in the waiting phase: it
    /// was cancelled or claimed since the caller read it.
    pub fn claim_independent_session_for_integration(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions
             SET status = 'running', independent_phase = ?1, error_message = NULL,
                 completion_reason = NULL, provider_metadata = NULL,
                 rate_limit_resets_at = NULL, rate_limit_kind = NULL, updated_at = ?2,
                 owner_pid = ?3, blox_command_id = NULL
             WHERE id = ?4 AND status = 'queued' AND independent_phase = ?5",
            params![
                IndependentPhase::Integrating.as_str(),
                now_timestamp(),
                std::process::id(),
                id,
                IndependentPhase::AwaitingIntegration.as_str(),
            ],
        )?;
        Ok(rows > 0)
    }

    /// Mark a session's commits as landed on its branch: move a `running`
    /// row from [`IndependentPhase::Integrating`] to
    /// [`IndependentPhase::Integrated`].
    ///
    /// The status is left alone; the row is finished by the ordinary
    /// `transition_from_running` write.
    ///
    /// Returns `false` if the row is not `running` in the integrating phase,
    /// which is how a caller learns that a Stop ended the row first.
    pub fn mark_independent_session_integrated(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions SET independent_phase = ?1, updated_at = ?2
             WHERE id = ?3 AND status = 'running' AND independent_phase = ?4",
            params![
                IndependentPhase::Integrated.as_str(),
                now_timestamp(),
                id,
                IndependentPhase::Integrating.as_str(),
            ],
        )?;
        Ok(rows > 0)
    }

    /// Give up an integration without ending the session's claim to a later
    /// one: move the phase from [`IndependentPhase::Integrating`] back to
    /// [`IndependentPhase::AwaitingIntegration`], whatever the status.
    ///
    /// For an integration that was interrupted, not refused: one a
    /// rate-limit or network pause cut short, or one a crash left behind.
    /// The status is left alone, so the caller pauses the row or leaves it
    /// ended, and [`Self::requeue_independent_session_for_integration`] or
    /// the launch resume puts it back on the queue.
    ///
    /// Returns `false` if the row is not in the integrating phase.
    pub fn return_independent_session_to_awaiting_integration(
        &self,
        id: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions SET independent_phase = ?1, updated_at = ?2
             WHERE id = ?3 AND independent_phase = ?4",
            params![
                IndependentPhase::AwaitingIntegration.as_str(),
                now_timestamp(),
                id,
                IndependentPhase::Integrating.as_str(),
            ],
        )?;
        Ok(rows > 0)
    }

    /// Put a session whose integration did not happen back on its branch's
    /// queue to try again: move a `cancelled`, `error` or `paused` row in
    /// [`IndependentPhase::AwaitingIntegration`] or
    /// [`IndependentPhase::Integrating`] to `queued` in the waiting phase.
    ///
    /// That covers a session stopped while it waited, one whose integration
    /// was stopped or failed, and one whose pause has cleared. Like
    /// [`Self::transition_app_quit_to_queued`], it clears the owner, error
    /// and reason, and takes only a branch-scoped row.
    ///
    /// Returns `false` for a row in any other state, including one that is
    /// already queued or running.
    pub fn requeue_independent_session_for_integration(
        &self,
        id: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions
             SET status = 'queued', independent_phase = ?1, owner_pid = NULL,
                 error_message = NULL, completion_reason = NULL,
                 rate_limit_resets_at = NULL, rate_limit_kind = NULL, updated_at = ?2
             WHERE id = ?3
               AND status IN ('cancelled', 'error', 'paused')
               AND independent_phase IN (?1, ?4)
               AND branch_id IS NOT NULL",
            params![
                IndependentPhase::AwaitingIntegration.as_str(),
                now_timestamp(),
                id,
                IndependentPhase::Integrating.as_str(),
            ],
        )?;
        Ok(rows > 0)
    }

    /// Put a session whose integration a rate-limit or network pause cut
    /// short back on its branch's queue, now that the pause is over: move a
    /// row that is still `paused` for that reason, in
    /// [`IndependentPhase::AwaitingIntegration`] or
    /// [`IndependentPhase::Integrating`], to `queued` in the waiting phase.
    ///
    /// This is [`Self::requeue_independent_session_for_integration`] for the
    /// automatic resume, which must lose to a Stop that ended the pause
    /// first: that one takes a `cancelled` row as well, because there the
    /// user asked for the retry.
    ///
    /// `provider_metadata` is left as it is. It holds the pause's retry
    /// bookkeeping, which the claim of the queued row carries over.
    ///
    /// Returns `false` if the row is no longer paused for a rate limit or a
    /// network failure, or is not waiting to integrate.
    pub fn requeue_paused_independent_session_for_integration(
        &self,
        id: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions
             SET status = 'queued', independent_phase = ?1, owner_pid = NULL,
                 error_message = NULL, completion_reason = NULL,
                 rate_limit_resets_at = NULL, rate_limit_kind = NULL, updated_at = ?2
             WHERE id = ?3
               AND status = 'paused'
               AND completion_reason = 'rate_limited'
               AND independent_phase IN (?1, ?4)
               AND branch_id IS NOT NULL",
            params![
                IndependentPhase::AwaitingIntegration.as_str(),
                now_timestamp(),
                id,
                IndependentPhase::Integrating.as_str(),
            ],
        )?;
        Ok(rows > 0)
    }

    /// Start a landed session round its life again: move the phase from
    /// [`IndependentPhase::Integrated`] back to
    /// [`IndependentPhase::Implementing`], with `base_sha` as the commit its
    /// new side worktree was created at.
    ///
    /// The status is left alone; the caller moves it through the ordinary
    /// resume.
    ///
    /// Returns `false` if the row is not in the integrated phase.
    pub fn restart_independent_session_implementation(
        &self,
        id: &str,
        base_sha: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions
             SET independent_phase = ?1, independent_base_sha = ?2, updated_at = ?3
             WHERE id = ?4 AND independent_phase = ?5",
            params![
                IndependentPhase::Implementing.as_str(),
                base_sha,
                now_timestamp(),
                id,
                IndependentPhase::Integrated.as_str(),
            ],
        )?;
        Ok(rows > 0)
    }
}
