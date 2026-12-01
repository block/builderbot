//! Landing an independent commit session on its branch.
//!
//! An independent commit session implements in a side worktree of its own
//! and then waits on its branch's queue (see
//! [`crate::store::IndependentPhase`] and [`super::independent`]). When the
//! queue reaches it, the row is claimed as the branch's one exclusive
//! session and handed to [`start_integration_session`], which is to an
//! integration what [`super::start_pipeline_session`] is to a pipeline:
//! deterministic work around an agent turn, on a thread that owns the row
//! from the claim on.
//!
//! - **Before the turn** ([`preflight`]): the checks that end the session
//!   without a turn (its side worktree gone, the branch's worktree in the
//!   middle of someone else's operation, uncommitted changes there to files
//!   the session touches), the snapshot of the branch's worktree, and the
//!   fast path, which lands the commits with a fast-forward when the branch
//!   has not moved. A session whose commits are on the branch already, from
//!   a landing that was never recorded, is recorded there and then.
//! - **The turn**: the session's conversation is loaded again, still in
//!   its side worktree, and asked to cherry-pick its commits into the
//!   branch's worktree ([`prompt`]). It is an ordinary [`super::start_session`]
//!   run whose config carries an [`IntegrationTurn`], which is what names
//!   the branch's worktree and the clone's git directory to the harness
//!   as additional directories, for this run only.
//! - **After the turn** ([`settle`]), from `finish_session_run` while the
//!   row is still `running`: a completed turn's worktree is validated, and
//!   either the session is marked integrated and the hooks record the
//!   branch's new `HEAD` on its commit, or the worktree is put back and
//!   the session fails. A Stop, an error and a pause put the worktree back
//!   too.
//!
//! The branch's worktree is only written by one of these at a time: the
//! row holds the branch's exclusive slot from its claim until its terminal
//! write, and every restore happens before that write.

mod literal;
mod preflight;
mod prompt;
mod recover;
mod settle;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use tauri::AppHandle;

use crate::store::{
    AcpConfigSelection, CompletionReason, QueuedSessionMessage, SessionStatus, Store,
};

use super::{
    RegistrationEpoch, SessionConfig, SessionRegistry, SessionStartOutcome, SessionStatusEvent,
};
use preflight::{Preflight, PreparedTurn};
use settle::LandingRecord;

pub(crate) use recover::{
    recover_interrupted_integrations, restore_before_ending, wait_for_branch_again,
};
pub use settle::IntegrationTurn;
pub(super) use settle::{decision_after_late_stop, settle_turn, wait_again};

/// What a queued start hands the runner for a session whose turn to
/// integrate has come. Everything here is read before the row is claimed.
pub struct IntegrationConfig {
    pub session_id: String,
    pub branch_id: String,
    pub project_id: String,
    /// The branch's name, which its worktree has checked out.
    pub branch_name: String,
    /// The session's working directory, in its side worktree.
    pub working_dir: PathBuf,
    /// The root of the branch's own worktree.
    pub main_worktree: PathBuf,
    /// The directory in the branch's worktree that matches `working_dir`:
    /// the worktree plus the repository subpath. The turn's commit is read
    /// from here ([`SessionConfig::commit_dir`]).
    pub commit_dir: PathBuf,
    /// The commit the side worktree was created at.
    pub base_sha: Option<String>,
    /// The conversation to load.
    pub agent_session_id: String,
    pub provider: Option<String>,
    /// The global git identity, for the commits the turn makes.
    pub extra_env: Vec<(String, String)>,
    pub acp_config_selection: Option<AcpConfigSelection>,
    /// A follow-up the user queued while the session waited, already
    /// claimed for sending. It goes at the end of the prompt, and back on
    /// the session's queue if no turn is started.
    pub queued_message: Option<QueuedSessionMessage>,
    /// When the session's harness can be expected to load the conversation
    /// again: some refuse a load until what served the last turn has gone
    /// (see `acp_client::session_reload_settle_time`). An agent turn waits
    /// for it; the fast path has nothing to load.
    pub load_not_before: Option<Instant>,
}

/// Run the integration of a session the caller has claimed: the row is
/// `running` in the integrating phase, under the caller's liveness hold.
///
/// Returns once the runner thread has the row, like
/// [`super::start_pipeline_session`], and registers it on the way in, so
/// nothing here can leave the claimed row without an owner: every failure
/// from this point is recorded on the row by the thread.
pub fn start_integration_session(
    config: IntegrationConfig,
    store: Arc<Store>,
    app_handle: AppHandle,
    registry: Arc<SessionRegistry>,
) -> SessionStartOutcome {
    // The same gate as every other start (see
    // `refuse_start_during_shutdown`). The phase stays `integrating` on the
    // cancelled row; nothing was done to the branch's worktree.
    if crate::app_lifecycle::is_quitting(&app_handle) {
        release_queued_message(&store, &config, "Staged was closing");
        return super::refuse_start_during_shutdown(
            &config.session_id,
            Some(config.branch_id.clone()),
            Some(config.project_id.clone()),
            &store,
            &app_handle,
            &registry,
        );
    }

    let (cancel_token, registration) = registry.register(&config.session_id);
    std::thread::spawn(move || {
        let run = IntegrationRun {
            config,
            store,
            app_handle,
            registry,
            registration,
        };
        match preflight::prepare(&run.config, &run.store, &cancel_token) {
            Preflight::Refused(error) => {
                log::warn!(
                    "Session {}: not integrating: {error}",
                    run.config.session_id
                );
                run.release_queued_message(&error);
                run.end(SessionStatus::Error, Some(error), CompletionReason::Crashed);
            }
            Preflight::Cancelled => {
                run.release_queued_message("The integration was stopped before it started");
                let reason = run.cancellation_reason();
                run.end(SessionStatus::Cancelled, None, reason);
            }
            Preflight::AlreadyLanded { commit } => run.finish_already_landed(&commit),
            Preflight::FastForwarded(prepared) => run.finish_fast_forward(prepared),
            Preflight::Turn(prepared) => run.start_turn(prepared),
        }
    });

    SessionStartOutcome::Started
}

/// A claimed integration on its runner thread.
struct IntegrationRun {
    config: IntegrationConfig,
    store: Arc<Store>,
    app_handle: AppHandle,
    registry: Arc<SessionRegistry>,
    registration: RegistrationEpoch,
}

impl IntegrationRun {
    fn turn(&self, prepared: &PreparedTurn) -> IntegrationTurn {
        IntegrationTurn {
            main_worktree: self.config.main_worktree.clone(),
            branch_name: self.config.branch_name.clone(),
            snapshot: prepared.snapshot.clone(),
            git_dir: prepared.git_dir.clone(),
            side_head: prepared.side_head.clone(),
            side_worktree: self.config.working_dir.clone(),
        }
    }

    fn cancellation_reason(&self) -> CompletionReason {
        self.registry
            .cancellation_completion_reason(&self.config.session_id)
            .unwrap_or(CompletionReason::Interrupted)
    }

    fn release_queued_message(&self, why: &str) {
        release_queued_message(&self.store, &self.config, why);
    }

    /// The session's commits were on the branch before anything was done:
    /// record the landing and end the session, with no agent turn.
    fn finish_already_landed(self, commit: &str) {
        // No turn carries the follow-up. It goes back on the session's
        // queue as it was, and the end of this run drains it as a message
        // to a landed session, which starts the session over.
        if let Some(message) = self.config.queued_message.as_ref() {
            if let Err(e) = self.store.release_queued_session_message(&message.id, None) {
                log::warn!(
                    "Session {}: could not put its queued follow-up {} back: {e}",
                    self.config.session_id,
                    message.id
                );
            }
        }
        let ending = already_landed_ending(&self.config, &self.store, commit, || {
            self.cancellation_reason()
        });
        self.end(ending.status, ending.error, ending.reason);
    }

    /// The fast-forward moved the branch: record it and end the session,
    /// with no agent turn.
    fn finish_fast_forward(self, prepared: PreparedTurn) {
        let turn = self.turn(&prepared);
        let ending = fast_forward_ending(&self.config, &self.store, &turn, || {
            self.cancellation_reason()
        });
        self.end(ending.status, ending.error, ending.reason);
    }

    /// Hand the row to an agent run that lands the commits.
    ///
    /// The registry entry is left for `start_session` to take over, as a
    /// pipeline's is at its AI handoff, so a Stop cannot fall between the
    /// two.
    fn start_turn(self, prepared: PreparedTurn) {
        let session_id = self.config.session_id.clone();
        let turn = self.turn(&prepared);
        let session_config = turn_session_config(&self.config, prepared, turn);
        let started = super::start_session(
            session_config,
            Arc::clone(&self.store),
            self.app_handle.clone(),
            Arc::clone(&self.registry),
        );
        match started {
            Ok(SessionStartOutcome::Started) => {}
            // No agent ran, so the branch's worktree is as the snapshot
            // found it and there is nothing to put back. The refusal and
            // the failed start have recorded the row's end themselves.
            Ok(SessionStartOutcome::RefusedShuttingDown) => {
                settle::discard_snapshot(&self.config.main_worktree, &session_id);
                self.release_queued_message("Staged was closing");
            }
            Err(error) => {
                log::error!("Session {session_id}: its integration turn did not start: {error}");
                settle::discard_snapshot(&self.config.main_worktree, &session_id);
                self.release_queued_message(&error);
                // Normally a no-op: `start_session` wrote the failed
                // start's terminal state while it held the entry. This is
                // the net under it, as for a pipeline's handoff.
                self.registry.mark_finished(&session_id, self.registration);
                let transitioned = super::finish_failed_before_run(
                    &session_id,
                    Some(self.config.branch_id.clone()),
                    Some(self.config.project_id.clone()),
                    &self.store,
                    &self.app_handle,
                    &error,
                );
                self.registry.deregister(&session_id, self.registration);
                if transitioned {
                    self.drain(false);
                }
            }
        }
    }

    /// The terminal write of an integration that ends without an agent
    /// run: marked, written, deregistered, announced, and the branch's
    /// queue moved along, in the order a pipeline keeps.
    fn end(self, status: SessionStatus, error: Option<String>, reason: CompletionReason) {
        let session_id = self.config.session_id.clone();
        self.registry.mark_finished(&session_id, self.registration);
        // No agent ran, so this ending says nothing about the network. A
        // session the rate-limit scheduler put back on the queue after a
        // network pause may be its network gate's probe, and the gate reads
        // a `completed` probe as a turn that got through. So it is told
        // first, before the row is written.
        abandon_network_probe(&self.app_handle, &session_id);
        let transitioned = self
            .store
            .transition_from_running(&session_id, status.clone(), error.as_deref(), Some(&reason))
            .unwrap_or(false);
        self.registry.deregister(&session_id, self.registration);
        let completed = status == SessionStatus::Completed;
        if transitioned && completed {
            crate::session_completion::run_completion_side_effects(
                &self.store,
                &self.app_handle,
                &session_id,
                Some(&self.config.branch_id),
                status.as_str(),
            );
        }
        super::emit_status(
            &self.app_handle,
            &session_id,
            status.as_str(),
            error,
            Some(&reason),
            None,
            Some(self.config.branch_id.clone()),
            Some(self.config.project_id.clone()),
        );
        if transitioned {
            self.drain(completed);
        }
        // An ending without an agent turn is the end of the run: a session
        // that landed by fast-forward, or whose row was deleted while it
        // waited to start, gives up its side worktree here.
        crate::branches::independent_cleanup::remove_side_worktree_after_run(
            &self.store,
            &self.config.working_dir,
            &self.config.session_id,
        );
    }

    fn drain(&self, drain_message: bool) {
        super::drain_queued_after_terminal_state(
            Arc::clone(&self.store),
            Arc::clone(&self.registry),
            self.app_handle.clone(),
            self.config.session_id.clone(),
            Some(self.config.branch_id.clone()),
            drain_message,
            crate::session_queue::KickSource::TerminalState,
        );
    }
}

/// Tell the rate-limit scheduler's network gate that `session_id`, if it is
/// the gate's probe, will give it no answer (see
/// `RateLimitScheduler::abandon_network_probe`).
fn abandon_network_probe(app_handle: &AppHandle, session_id: &str) {
    use tauri::Manager;
    if let Some(scheduler) =
        app_handle.try_state::<Arc<crate::rate_limit_scheduler::RateLimitScheduler>>()
    {
        scheduler.abandon_network_probe(session_id, crate::store::now_timestamp());
    }
}

/// What the row of an integration that had no agent run is ended with.
#[derive(Debug, PartialEq, Eq)]
struct Ending {
    status: SessionStatus,
    error: Option<String>,
    reason: CompletionReason,
}

/// Settle a fast-forward that moved the branch to the session's commits.
///
/// Recorded, it is a completed integration: the snapshot is let go, the
/// phase moves on ([`settle::record_landing`]), and the branch's new
/// `HEAD` is linked to the session's commit by the detection a turn's
/// hooks run (`HEAD` against the tip the branch was at). A row that left
/// `running` under the fast-forward (a Stop's own write, or a delete) has
/// its commits taken back off the branch; `stop_reason` is asked for why.
fn fast_forward_ending(
    config: &IntegrationConfig,
    store: &Arc<Store>,
    turn: &IntegrationTurn,
    stop_reason: impl FnOnce() -> CompletionReason,
) -> Ending {
    let session_id = config.session_id.as_str();
    // A fast-forward leaves the session's own commits on the branch: the
    // last of them is where the branch is.
    let landed = settle::Landed {
        side_head: &turn.side_head,
        at: &turn.side_head,
    };
    match settle::record_landing(store, &turn.main_worktree, session_id, Some(landed)) {
        LandingRecord::Recorded => {
            super::detect_session_commit(
                session_id,
                &config.commit_dir,
                Some(&turn.snapshot.tip),
                None,
                None,
                store,
            );
            Ending {
                status: SessionStatus::Completed,
                error: None,
                reason: CompletionReason::TurnComplete,
            }
        }
        LandingRecord::RowEnded => {
            let restored = settle::restore_main_worktree(turn, session_id, store);
            Ending {
                status: SessionStatus::Cancelled,
                error: restored.to_report(),
                reason: stop_reason(),
            }
        }
        LandingRecord::SnapshotKept(why) => {
            let restored = settle::restore_main_worktree(turn, session_id, store);
            Ending {
                status: SessionStatus::Error,
                error: Some(format!(
                    "The integration did not land: {why}. {}",
                    restored.text
                )),
                reason: CompletionReason::Crashed,
            }
        }
        LandingRecord::Unrecorded(why) => Ending {
            status: SessionStatus::Error,
            error: Some(format!(
                "The session's commits are on {} by fast-forward, but the session could not \
                 be marked as landed: {why}. The commits were left on the branch.",
                turn.branch_name
            )),
            reason: CompletionReason::Crashed,
        },
    }
}

/// Settle a session whose commits were found on its branch already (see
/// `preflight::already_on_branch`), with `commit` the one on the branch
/// that is the last of them.
///
/// It is the landing the session never got to record: the phase moves on
/// ([`settle::record_landing`], which has no snapshot to let go of here,
/// and deletes the mark an interrupted landing left) and `commit` goes on
/// the session's commit row. Nothing is done to the
/// branch's worktree, so a row that left `running` in the meantime has
/// nothing to be put back.
fn already_landed_ending(
    config: &IntegrationConfig,
    store: &Arc<Store>,
    commit: &str,
    stop_reason: impl FnOnce() -> CompletionReason,
) -> Ending {
    let session_id = config.session_id.as_str();
    match settle::record_landing(store, &config.main_worktree, session_id, None) {
        LandingRecord::Recorded => {
            record_session_commit_at(store, session_id, commit);
            Ending {
                status: SessionStatus::Completed,
                error: None,
                reason: CompletionReason::TurnComplete,
            }
        }
        LandingRecord::RowEnded => Ending {
            status: SessionStatus::Cancelled,
            error: None,
            reason: stop_reason(),
        },
        LandingRecord::SnapshotKept(why) | LandingRecord::Unrecorded(why) => Ending {
            status: SessionStatus::Error,
            error: Some(format!(
                "The session's commits are on {} already, but the session could not be marked \
                 as landed: {why}. Retry to record it.",
                config.branch_name
            )),
            reason: CompletionReason::Crashed,
        },
    }
}

/// Put `sha`, a commit on the session's branch, on the session's commit
/// row: what [`super::detect_session_commit`] does with the branch's
/// `HEAD` after a turn, for a commit that is not `HEAD` or that no turn
/// of this run made.
fn record_session_commit_at(store: &Store, session_id: &str, sha: &str) {
    let commit = match store.get_commit_by_session(session_id) {
        Ok(Some(commit)) => commit,
        // Its pending commit was deleted and the session kept.
        Ok(None) => return,
        Err(e) => {
            log::error!("Session {session_id}: could not read its commit row: {e}");
            return;
        }
    };
    if commit.sha.as_deref() == Some(sha) {
        return;
    }
    let recorded = if commit.sha.is_none() {
        store
            .complete_pending_commit_sha(&commit.id, &commit.branch_id, sha)
            .map(|_| ())
    } else {
        match store.get_commit_by_sha(&commit.branch_id, sha) {
            Ok(Some(existing)) if existing.id != commit.id => {
                log::warn!(
                    "Session {session_id}: the commit {sha} already has the row {}; leaving \
                     the session's own row as it is",
                    existing.id
                );
                Ok(())
            }
            Ok(_) => store.update_commit_sha(&commit.id, sha),
            Err(e) => Err(e),
        }
    };
    if let Err(e) = recorded {
        log::error!("Session {session_id}: could not record its commit {sha}: {e}");
    }
}

/// The run config of an integration turn.
///
/// It differs from a resume of the same session in what makes the turn an
/// integration: the pre-run `HEAD` is the branch's tip, not the side
/// worktree's; the commit is read from the branch's worktree
/// (`commit_dir`); and `integration` carries what the end of the run needs
/// to check the branch's worktree or put it back. Carrying it is also what
/// has the harness told about the branch's worktree and the clone's git
/// directory ([`IntegrationTurn::additional_directories`]): this is the
/// one place a run is given a turn.
fn turn_session_config(
    config: &IntegrationConfig,
    prepared: PreparedTurn,
    turn: IntegrationTurn,
) -> SessionConfig {
    let queued_message = config.queued_message.as_ref();
    SessionConfig {
        session_id: config.session_id.clone(),
        prompt: prepared.prompt,
        working_dir: config.working_dir.clone(),
        agent_session_id: Some(config.agent_session_id.clone()),
        pre_head_sha: Some(prepared.tip),
        provider: config.provider.clone(),
        workspace_name: None,
        extra_env: config.extra_env.clone(),
        mcp_project_id: None,
        action_executor: None,
        action_registry: None,
        remote_working_dir: None,
        image_ids: queued_message
            .map(|message| message.image_ids.clone())
            .unwrap_or_default(),
        queued_message_id: queued_message.map(|message| message.id.clone()),
        acp_config_selection: config.acp_config_selection.clone(),
        branch_id: Some(config.branch_id.clone()),
        project_id: Some(config.project_id.clone()),
        expose_pikchr_tools: false,
        parent_project_note_id: None,
        background_hold: crate::session_commands::default_background_hold(),
        commit_dir: Some(config.commit_dir.clone()),
        integration: Some(turn),
    }
}

/// Put the follow-up the start claimed back on the session's queue: the
/// turn that would have carried it is not happening.
fn release_queued_message(store: &Store, config: &IntegrationConfig, why: &str) {
    let Some(message) = config.queued_message.as_ref() else {
        return;
    };
    if let Err(e) = store.release_queued_session_message(&message.id, Some(why)) {
        log::warn!(
            "Session {}: could not put its queued follow-up {} back: {e}",
            config.session_id,
            message.id
        );
    }
}

/// Tell every client a session is back on its branch's queue to integrate.
pub(crate) fn announce_requeued<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    session_id: &str,
    branch_id: &str,
    project_id: Option<String>,
) {
    crate::web_server::emit_to_all(
        app_handle,
        "session-status-changed",
        SessionStatusEvent {
            session_id: session_id.to_string(),
            status: SessionStatus::Queued.as_str().to_string(),
            error_message: None,
            completion_reason: None,
            rate_limit_resets_at: None,
            rate_limit_kind: None,
            branch_id: Some(branch_id.to_string()),
            project_id,
            session_type: Some("commit".to_string()),
            dependency_skipped: false,
        },
    );
}
