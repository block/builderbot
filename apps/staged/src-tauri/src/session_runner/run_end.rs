//! The part of a run's end that records it: from the decision the run
//! reached to the write that takes its row out of `running`.
//!
//! [`finish_session_run`](super::finish_session_run) decides how a run
//! ended from the agent's result, and announces, deregisters and drains
//! once the row says so. What lies between is [`record_run_end`], and it
//! is here, apart from the rest, because none of it needs the app: it
//! reads and writes the store, the registry and the worktrees, so a test
//! can drive it and look at the row while it works.
//!
//! The order of its steps is what other code relies on:
//!
//! 1. **An integration turn is settled** while the row is still `running`
//!    ([`integration::settle_turn`]). The row is what holds the branch's
//!    exclusive slot, so nothing else can start in the branch's worktree
//!    while it is checked or put back. A turn that fails the check is not
//!    a completed one for anything below.
//! 2. **The post-completion hooks** read what the turn left: a commit,
//!    a note. For an integration that is the branch's `HEAD`, which is why
//!    they come after the worktree has been checked or put back.
//! 3. **A late Stop** (one that landed during 1 or 2) replaces the
//!    decision.
//! 4. **The write**: the row parks for integration, pauses for a provider
//!    limit or the network, or ends. A paused integration is moved back to
//!    the phase that waits for the branch first.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::late_stop::TerminalDecision;
use super::{
    detect_turn_artifacts, independent, integration, terminal_state_completed_successfully,
    RateLimitRecovery, RegistrationEpoch, SessionConfig, SessionRegistry,
};
use crate::note_tool::{NoteSubmission, NoteSubmissionSource};
use crate::rate_limit_scheduler::RateLimitScheduler;
use crate::store::{CompletionReason, SessionStatus, Store};

/// What [`record_run_end`] recorded, for the rest of the run's end.
pub(super) struct RecordedRunEnd {
    /// The status the run ended with, after its integration was settled and
    /// a late Stop was folded in. For a row that parked it is the status
    /// the turn would have ended with, not `queued`.
    pub(super) status: &'static str,
    pub(super) error: Option<String>,
    pub(super) completion_reason: CompletionReason,
    /// Set when the row was paused, not ended.
    pub(super) rate_limit_recovery: Option<RateLimitRecovery>,
    /// Whether the turn completed, as the hooks were told.
    pub(super) completed_successfully: bool,
    /// The row was to go back on its branch's queue to integrate, in place
    /// of ending.
    pub(super) parks_for_integration: bool,
    /// Whether this run's write took the row out of `running`. `false`
    /// when something else had already (a Stop's own write, a delete).
    pub(super) transitioned: bool,
    /// A note collected from the workstation outbox that the hooks ran for
    /// and could not store.
    pub(super) collected_note_unstored: bool,
    /// A valid note collected from the workstation outbox that the hooks
    /// were never handed, because the row did not complete.
    pub(super) collected_note_hooks_skipped: bool,
}

/// Record the end of `config`'s run, which decided `decided`, and take its
/// row out of `running`: see the module docs for the steps and their order.
///
/// `cancel_requested` is the Stop the run had already seen when it decided;
/// `cancel_token` is read again here for one that landed since.
/// `registration` is the run's registry entry, which is marked finished
/// before the write and left for the caller to remove after it.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_run_end(
    config: &SessionConfig,
    decided: TerminalDecision,
    turn_start_message_id: i64,
    cancel_requested: bool,
    cancel_token: &CancellationToken,
    registration: RegistrationEpoch,
    store: &Arc<Store>,
    registry: &SessionRegistry,
    rate_limit_scheduler: Option<&RateLimitScheduler>,
    note_submission: Option<NoteSubmission>,
) -> RecordedRunEnd {
    let session_id = config.session_id.as_str();

    // The turn that lands an independent commit session wrote in the
    // branch's own worktree. Before anything is recorded, a turn that
    // completed has that worktree checked, and one that did not land, by
    // that check or by how it ended, has it put back, here, while the row
    // still holds the branch's exclusive slot. A turn that fails the check
    // is no longer a completed one for what follows.
    //
    // What settling could not put right is kept beside the decision, for
    // the late-Stop check below, which replaces the decision and its text.
    let (
        (new_status, error_msg, completion_reason, rate_limit_recovery),
        integration_needs_attention,
    ) = match config.integration.as_ref() {
        Some(turn) => {
            let settled = integration::settle_turn(turn, session_id, store, decided);
            (settled.decision, settled.attention)
        }
        None => (decided, None),
    };

    let completed_successfully =
        terminal_state_completed_successfully(new_status, &completion_reason);

    // Run post-completion hooks before transitioning status.
    // These detect artifacts produced by the session (commits, notes).
    //
    // The run's result only materializes once the connection *settles*
    // (the agent is torn down) — under a background hold that is
    // quiescence or the hold cap, not the prompt resolving — so a commit
    // made by an out-of-turn background continuation is visible to these
    // hooks.
    //
    // A note collected from the workstation outbox that the hooks could not
    // store stays there: see `RunEndForOutbox::collected_note_unstored`.
    let note_collected_from_outbox = note_submission
        .as_ref()
        .is_some_and(|submission| submission.source == NoteSubmissionSource::Outbox);
    // Whether that note is fit to store. One that is, on a row that does not
    // complete, is never handed to the hooks: see
    // `RunEndForOutbox::collected_note_hooks_skipped`.
    let collected_note_is_valid = note_submission.as_ref().is_some_and(|submission| {
        submission.source == NoteSubmissionSource::Outbox
            && crate::pikchr_validation::validate_pikchr_blocks(&submission.body)
                .into_iter()
                .next()
                .is_none()
    });
    // An independent commit session that is still implementing ran this
    // turn in its side worktree. Its commits are not on the branch, so the
    // hooks leave the commit row alone, and what the turn left there
    // decides below whether the session parks for integration.
    let implementing_session = independent::implementing_session(store, session_id);
    let hooks = detect_turn_artifacts(
        config,
        completed_successfully,
        &completion_reason,
        implementing_session.is_some(),
        store,
        turn_start_message_id,
        note_submission,
    );
    let implementation_turn_end = implementing_session
        .as_ref()
        .filter(|_| completed_successfully)
        .map(|session| independent::implementation_turn_end(session, &config.working_dir));
    let collected_note_unstored =
        note_collected_from_outbox && hooks.is_some_and(|hooks| !hooks.note_stored);
    let collected_note_hooks_skipped = collected_note_is_valid && hooks.is_none();

    // The registry entry is still in place during the hooks, so a Stop
    // that lands while they run fires this token: `cancel` answers `true`
    // and `cancel_session_impl` writes nothing, leaving this thread to
    // record it. (It used to find the entry already gone and write
    // `cancelled` straight to the row; same outcome, different writer.)
    // Only a Stop *newer* than the one the run read to decide
    // (`cancel_requested`) counts — one it already saw may have been
    // folded into `completed` deliberately, see
    // `completed_turn_survives_late_cancel`.
    //
    // It replaces the whole decision, the rate-limit recovery included: the
    // write below pauses the row exactly when the recovery is still set, so
    // a Stop that kept it would be announced as `cancelled` and stored as
    // `paused`, for the scheduler to restart.
    let late_stop_reason = (!cancel_requested && cancel_token.is_cancelled()).then(|| {
        log::info!("Session {session_id} cancelled during its post-completion hooks");
        registry
            .cancellation_completion_reason(session_id)
            .unwrap_or(CompletionReason::Interrupted)
    });
    //
    // An integration whose worktree was left needing attention still says
    // so on the stopped row: the call below is `late_stop`'s
    // `terminal_decision_after_late_stop` plus that text, and nothing more
    // for every other run.
    let (new_status, error_msg, completion_reason, rate_limit_recovery) =
        integration::decision_after_late_stop(
            (
                new_status,
                error_msg,
                completion_reason,
                rate_limit_recovery,
            ),
            integration_needs_attention,
            late_stop_reason,
        );

    // Decided: from here the entry is a finished turn's, and a Resume that
    // wins the row between the write below and the deregister must not
    // inherit a Stop that was aimed at this turn (see `mark_finished`).
    registry.mark_finished(session_id, registration);
    let status_enum = SessionStatus::parse(new_status).unwrap();
    // An implementation turn that left commits does not end its session:
    // the row goes back on the branch's queue to wait for its turn to
    // integrate. Decided after the late-Stop check, so a Stop wins over it.
    let parks_for_integration = independent::parks_for_integration(
        implementation_turn_end,
        new_status,
        cancel_token.is_cancelled(),
    );
    let transitioned = if parks_for_integration {
        independent::park_for_integration(store, session_id)
    } else if let Some(recovery) = rate_limit_recovery.as_ref() {
        // A paused integration goes back to waiting for the branch: its
        // row is about to stop counting as one of the branch's running
        // sessions, and the branch's worktree has been put back for the
        // next of them.
        if config.integration.is_some() {
            integration::wait_again(store, session_id);
        }
        // Status flip and retry bookkeeping land in one write, so a
        // scheduler tick can never see a paused row without bookkeeping
        // and double-count the attempt.
        crate::rate_limit_scheduler::pause_for_rate_limit(
            store,
            rate_limit_scheduler,
            session_id,
            error_msg.as_deref(),
            recovery.resets_at.as_deref(),
            recovery.kind.as_deref(),
            crate::store::now_timestamp(),
        )
        .unwrap_or_else(|e| {
            log::warn!("Failed to pause rate-limited session {session_id}: {e}");
            false
        })
    } else {
        // A session that was continued after it landed, and whose turn
        // left nothing in its new side worktree, is a landed session again
        // before it ends (see `independent::return_to_integrated`).
        if let Some(session) = implementing_session.as_ref() {
            if independent::left_nothing_behind(
                implementation_turn_end,
                new_status,
                cancel_token.is_cancelled(),
                session,
                &config.working_dir,
            ) {
                independent::return_to_integrated(store, session_id);
            }
        }
        store
            .transition_from_running(
                session_id,
                status_enum.clone(),
                error_msg.as_deref(),
                Some(&completion_reason),
            )
            .unwrap_or(false)
    };

    RecordedRunEnd {
        status: new_status,
        error: error_msg,
        completion_reason,
        rate_limit_recovery,
        completed_successfully,
        parks_for_integration,
        transitioned,
        collected_note_unstored,
        collected_note_hooks_skipped,
    }
}
