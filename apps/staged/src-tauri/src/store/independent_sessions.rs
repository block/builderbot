//! Phase transitions for independent commit sessions.
//!
//! An independent commit session implements its change in a private side
//! worktree, in parallel with the branch's other work. It then joins the
//! branch's serial queue and applies its commits to the branch's own
//! worktree when its turn comes. [`IndependentPhase`] says which part of
//! that life a session is in; a session with no phase is a serial one, and
//! one write here matches it: the conversion, which takes a serial session
//! that is still waiting on the queue and has it implement independently
//! instead.
//!
//! Each write is a single compare-and-set `UPDATE`: it names the phase (and,
//! where the status moves too, the status) the caller believes the row is
//! in, and returns `false` without writing when the row is somewhere else.
//! A caller that loses a race (a Stop that cancelled the row first, another
//! claim) learns so from the return value.
//!
//! ```text
//! (serial, queued)
//!       │ convert
//!       ▼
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
//! The restart is a Continue of a session that has landed. It is a claim,
//! like the one for integration: the row goes to `running` and to the
//! implementing phase in one write, with its base cleared until the new
//! side worktree exists. A restart that does not get that far is taken
//! back, and so is a round that ends with nothing new to land; both
//! return the row to `integrated`.
//!
//! Like every write that moves a row into or out of `running`, the ones
//! here that change the status restamp `updated_at`, which the
//! stranded-session sweep's compare-and-swap relies on. The phase-only
//! writes restamp it as well, because a phase change is a lifecycle change.
//! Only the base commit is bookkeeping and leaves it alone. None of them
//! touches `created_at`: the branch drain orders queued rows by it, and a
//! session returning to the queue keeps the place it had when it was
//! started.
//!
//! Every write that lands marks its session on the session feed
//! ([`super::session_feed`]), the phase and the base commit included: the
//! session stream sends the row, and a pane reads the phase from it.

use rusqlite::params;

use super::models::IndependentPhase;
use super::sessions::PROVIDER_METADATA_WITHOUT_AUTO_RECOVERY_SQL;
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
        Ok(self.mark_session_written(id, rows))
    }

    /// Turn a serial session that is waiting on its branch's queue into an
    /// independent one and claim it, for this process: move a `queued` row
    /// with no phase to `running` in [`IndependentPhase::Implementing`], on
    /// `provider`.
    ///
    /// This is [`Self::transition_queued_to_running`] with the phase and the
    /// provider written in the same statement, and it resets the same
    /// fields. One write, so a session that is refused is left exactly as it
    /// was, and one that is taken is never seen `queued` in the implementing
    /// phase, where the drain would start it without having been asked.
    ///
    /// Only a session that has never started is taken. `expected_agent_id`
    /// is the `agent_id` the caller read off the row and judged by: nothing,
    /// or the marker of a start that never reached its agent. A row whose
    /// `agent_id` is anything else by now has a conversation, and work in
    /// the branch's worktree that a side worktree would not have. A pipeline
    /// row (a rebase, a squash, a push) is never taken either.
    ///
    /// `provider` is the harness the caller checked can run an independent
    /// session, written here so that it is the one that runs.
    ///
    /// `working_dir` is the directory in the session's side worktree that
    /// its agent will run in. It is written here, before that worktree
    /// exists, as an immediate independent start's insert writes it: the
    /// row is `running` in the implementing phase from this write on, and a
    /// Stop or a failure while the worktree is prepared leaves it at rest
    /// there. What the row says of its worktree is then what a Resume is
    /// decided by. It replaces whatever the row had, which for a serial
    /// session is nothing or the branch's own worktree.
    ///
    /// Returns `false` if the row is not such a session any more: it was
    /// claimed, cancelled, deleted or resumed since the caller read it, or
    /// is already an independent session.
    pub fn claim_queued_session_as_independent(
        &self,
        id: &str,
        expected_agent_id: Option<&str>,
        provider: &str,
        working_dir: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions
             SET status = 'running', independent_phase = ?1, provider = ?2, working_dir = ?7,
                 error_message = NULL, completion_reason = NULL, provider_metadata = NULL,
                 rate_limit_resets_at = NULL, rate_limit_kind = NULL, updated_at = ?3,
                 owner_pid = ?4, blox_command_id = NULL
             WHERE id = ?5 AND status = 'queued' AND independent_phase IS NULL
               AND agent_id IS ?6 AND pipeline IS NULL AND branch_id IS NOT NULL",
            params![
                IndependentPhase::Implementing.as_str(),
                provider,
                now_timestamp(),
                std::process::id(),
                id,
                expected_agent_id,
                working_dir,
            ],
        )?;
        Ok(self.mark_session_status_written(id, rows))
    }

    /// Claim a queued implementation, for this process: move a `queued` row
    /// in [`IndependentPhase::Implementing`] to `running`, naming the
    /// directory it will run in.
    ///
    /// This is [`Self::transition_queued_to_running`] for a session that
    /// waited on the queue for a parallel slot, and it resets the same
    /// fields. A row queued in this phase was inserted with no working
    /// directory, since nothing resolves one for a queued row, and nothing
    /// else writes it until the session's context has been built, which is
    /// after its side worktree has been created and the branch's prerun
    /// actions have run in it. `working_dir` is written in the claim so
    /// that a row is never `running` in this phase without it: see
    /// [`Self::claim_queued_session_as_independent`].
    ///
    /// A row that names a directory already keeps it. That is a session
    /// which ran before and was put back on the queue, and the directory is
    /// where it ran.
    ///
    /// Returns `false` if the row is not `queued` in the implementing
    /// phase: it was cancelled or claimed since the caller read it.
    pub fn claim_queued_implementation(
        &self,
        id: &str,
        working_dir: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions
             SET status = 'running',
                 working_dir = CASE WHEN working_dir = '' THEN ?1 ELSE working_dir END,
                 error_message = NULL, completion_reason = NULL, provider_metadata = NULL,
                 rate_limit_resets_at = NULL, rate_limit_kind = NULL, updated_at = ?2,
                 owner_pid = ?3, blox_command_id = NULL
             WHERE id = ?4 AND status = 'queued' AND independent_phase = ?5",
            params![
                working_dir,
                now_timestamp(),
                std::process::id(),
                id,
                IndependentPhase::Implementing.as_str(),
            ],
        )?;
        Ok(self.mark_session_status_written(id, rows))
    }

    /// Park a session whose implementation turn ended with commits: move it
    /// from `running` in [`IndependentPhase::Implementing`] to `queued` in
    /// [`IndependentPhase::AwaitingIntegration`], back on its branch's queue.
    ///
    /// The owner, error and reason are cleared, as for any queued row. The
    /// agent's session id is kept, because the queue resumes that
    /// conversation when the row reaches the head.
    ///
    /// This write stands where a serial session's completion would, and it
    /// ends the same thing: the implementation's turn finished, so a
    /// rate-limit episode it was in is over. The retry bookkeeping of that
    /// episode is dropped from the provider metadata, as
    /// [`Self::transition_from_running`] drops it for a completed turn.
    /// Left there, the queue's claim would carry it into the landing, which
    /// would start with the implementation's attempts already counted and,
    /// where the implementation's first limit was over a day earlier, give
    /// up at its first pause.
    ///
    /// Returns `false` if the row is not `running` in the implementing
    /// phase: it was stopped first, or is not an independent session.
    pub fn park_independent_session_for_integration(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            &format!(
                "UPDATE sessions
                 SET status = 'queued', independent_phase = ?1, owner_pid = NULL,
                     error_message = NULL, completion_reason = NULL,
                     provider_metadata = {PROVIDER_METADATA_WITHOUT_AUTO_RECOVERY_SQL},
                     rate_limit_resets_at = NULL, rate_limit_kind = NULL, updated_at = ?2
                 WHERE id = ?3 AND status = 'running' AND independent_phase = ?4"
            ),
            params![
                IndependentPhase::AwaitingIntegration.as_str(),
                now_timestamp(),
                id,
                IndependentPhase::Implementing.as_str(),
            ],
        )?;
        Ok(self.mark_session_status_written(id, rows))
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
        Ok(self.mark_session_status_written(id, rows))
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
        Ok(self.mark_session_written(id, rows))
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
        Ok(self.mark_session_written(id, rows))
    }

    /// Put a session whose integration did not happen back on its branch's
    /// queue to try again: move a `cancelled`, `error` or `paused` row in
    /// [`IndependentPhase::AwaitingIntegration`] or
    /// [`IndependentPhase::Integrating`] to `queued` in the waiting phase.
    ///
    /// That covers a session stopped while it waited, one whose integration
    /// was stopped or failed, and one that is paused. Like
    /// [`Self::transition_app_quit_to_queued`], it clears the owner, error
    /// and reason, and takes only a branch-scoped row.
    ///
    /// This is the requeue someone asked for (a Retry, a reply, the resume
    /// at launch), not the one a pause's own timer makes, which is
    /// [`Self::requeue_paused_independent_session_for_integration`]. So it
    /// starts the landing's retry count again: the rate-limit bookkeeping is
    /// dropped from the provider metadata, as a manual resume of any other
    /// session clears it. Kept, a landing that had given up on its retries
    /// would give up again at the first pause of every later attempt.
    ///
    /// Returns `false` for a row in any other state, including one that is
    /// already queued or running.
    pub fn requeue_independent_session_for_integration(
        &self,
        id: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            &format!(
                "UPDATE sessions
                 SET status = 'queued', independent_phase = ?1, owner_pid = NULL,
                     error_message = NULL, completion_reason = NULL,
                     provider_metadata = {PROVIDER_METADATA_WITHOUT_AUTO_RECOVERY_SQL},
                     rate_limit_resets_at = NULL, rate_limit_kind = NULL, updated_at = ?2
                 WHERE id = ?3
                   AND status IN ('cancelled', 'error', 'paused')
                   AND independent_phase IN (?1, ?4)
                   AND branch_id IS NOT NULL"
            ),
            params![
                IndependentPhase::AwaitingIntegration.as_str(),
                now_timestamp(),
                id,
                IndependentPhase::Integrating.as_str(),
            ],
        )?;
        Ok(self.mark_session_status_written(id, rows))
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
    /// `provider_metadata` is left as it is, which is the one difference
    /// between the two writes. It holds the pause's retry bookkeeping, which
    /// the claim of the queued row carries over, so that the next pause of
    /// the same episode counts as the next.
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
        Ok(self.mark_session_status_written(id, rows))
    }

    /// Claim a landed session to go round its life again, for this process:
    /// move a row that is at rest in [`IndependentPhase::Integrated`] to
    /// `running` in [`IndependentPhase::Implementing`], with no base commit.
    ///
    /// This is the claim of an ordinary resume
    /// ([`Self::transition_to_running_clearing_agent_id`]) with the phase
    /// moved in the same write, so the row is never seen at rest in the
    /// implementing phase before its side worktree has been made again. The
    /// phase is written here, before that worktree exists, because the
    /// rule that removes side worktrees reads it: a directory whose row
    /// still said `integrated` would be taken for a leftover.
    ///
    /// The base is cleared, not carried over. It named the worktree the
    /// session landed from, and "no base" is how a `running` implementing
    /// row says its worktree is still being prepared. The caller records
    /// the new one with [`Self::finish_independent_session_restart`].
    ///
    /// Returns `false` if the row is not at rest in the integrated phase:
    /// another claim won, or the session has not landed.
    pub fn claim_independent_session_restart(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions
             SET status = 'running', independent_phase = ?1, independent_base_sha = NULL,
                 error_message = NULL, completion_reason = NULL, provider_metadata = NULL,
                 rate_limit_resets_at = NULL, rate_limit_kind = NULL, updated_at = ?2,
                 owner_pid = ?3, blox_command_id = NULL
             WHERE id = ?4
               AND status IN ('completed', 'cancelled', 'error', 'paused')
               AND independent_phase = ?5",
            params![
                IndependentPhase::Implementing.as_str(),
                now_timestamp(),
                std::process::id(),
                id,
                IndependentPhase::Integrated.as_str(),
            ],
        )?;
        Ok(self.mark_session_status_written(id, rows))
    }

    /// Record the commit a restarted session's new side worktree was
    /// created at, which ends the restart: the row is an implementing
    /// session like any other from here.
    ///
    /// Takes only the row [`Self::claim_independent_session_restart`] left:
    /// `running`, implementing, with no base. Nothing else produces that on
    /// a session that has landed, and a resume in place is refused while
    /// the base is missing, so a `true` here means the restart still owns
    /// the row.
    ///
    /// Leaves `updated_at` alone, like
    /// [`Self::set_session_independent_base_sha`].
    ///
    /// Returns `false` if the row was stopped or deleted while its worktree
    /// was made.
    pub fn finish_independent_session_restart(
        &self,
        id: &str,
        base_sha: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE sessions SET independent_base_sha = ?1
             WHERE id = ?2 AND status = 'running' AND independent_phase = ?3
               AND independent_base_sha IS NULL",
            params![base_sha, id, IndependentPhase::Implementing.as_str()],
        )?;
        Ok(self.mark_session_written(id, rows))
    }

    /// Give up a restart that did not get as far as its agent: move a row
    /// that is at rest in [`IndependentPhase::Implementing`] with no base
    /// commit, and whose commit is on the branch, back to
    /// [`IndependentPhase::Integrated`].
    ///
    /// That is the row of a restart that was stopped, or failed, while its
    /// side worktree was made. Nothing of the new round exists, so the
    /// session is what it was before: landed, and continued by starting
    /// over. A session on its first round is never matched, whatever
    /// became of its worktree, because its commit has no SHA until it
    /// lands.
    ///
    /// The status is left alone: the row keeps how the restart ended.
    ///
    /// Returns `false` for a row in any other state, a `running` one
    /// included.
    pub fn abandon_independent_session_restart(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            &format!(
                "UPDATE sessions SET independent_phase = ?1, updated_at = ?2
                 WHERE id = ?3 AND {}",
                abandoned_restart()
            ),
            params![IndependentPhase::Integrated.as_str(), now_timestamp(), id],
        )?;
        Ok(self.mark_session_written(id, rows))
    }

    /// [`Self::abandon_independent_session_restart`] for every session: the
    /// restarts a crash or a quit cut off while their worktrees were made,
    /// which had no run left to give them up. Returns the sessions it put
    /// back, sorted.
    pub fn abandon_interrupted_independent_session_restarts(
        &self,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "UPDATE sessions SET independent_phase = ?1, updated_at = ?2
             WHERE {}
             RETURNING id",
            abandoned_restart()
        ))?;
        let mut ids = stmt
            .query_map(
                params![IndependentPhase::Integrated.as_str(), now_timestamp()],
                |row| row.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        self.mark_sessions_written(&ids);
        ids.sort();
        Ok(ids)
    }

    /// End a round that left nothing to land: move a `running` row whose
    /// commit is on the branch from [`IndependentPhase::Implementing`] back
    /// to [`IndependentPhase::Integrated`].
    ///
    /// For the turn of a restarted session that made no commit (a question
    /// answered, say). Everything the session made is on the branch, which
    /// is what the integrated phase means, so the session gives up its side
    /// worktree again instead of keeping it, and its branch, as unlanded
    /// work would.
    ///
    /// Like [`Self::mark_independent_session_integrated`], the status is
    /// left alone and the row is finished by the ordinary
    /// `transition_from_running` write. A session on its first round is
    /// never matched: its commit has no SHA.
    ///
    /// Returns `false` if the row is not `running` in the implementing
    /// phase with a landed commit.
    pub fn return_independent_session_to_integrated(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            &format!(
                "UPDATE sessions SET independent_phase = ?1, updated_at = ?2
                 WHERE id = ?3 AND status = 'running' AND independent_phase = ?4
                   AND {HAS_LANDED_COMMIT}"
            ),
            params![
                IndependentPhase::Integrated.as_str(),
                now_timestamp(),
                id,
                IndependentPhase::Implementing.as_str(),
            ],
        )?;
        Ok(self.mark_session_written(id, rows))
    }
}

/// A `sessions` row whose commit is on its branch: the session has landed
/// at least once. A `commits` row only ever gets its SHA from the branch.
const HAS_LANDED_COMMIT: &str = "EXISTS (SELECT 1 FROM commits
     WHERE commits.session_id = sessions.id AND commits.sha IS NOT NULL)";

/// A `sessions` row a restart left without getting to its agent (see
/// [`Store::abandon_independent_session_restart`]), as a `WHERE` condition.
fn abandoned_restart() -> String {
    format!(
        "status != 'running'
         AND independent_phase = '{}'
         AND independent_base_sha IS NULL
         AND {HAS_LANDED_COMMIT}",
        IndependentPhase::Implementing.as_str()
    )
}
