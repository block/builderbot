//! Getting an independent commit session through its branch's queue to
//! land.
//!
//! An independent commit session that has implemented waits on its branch's
//! queue as an exclusive row (see [`store::IndependentPhase`]). This module
//! is what the commands do with such a row; the work itself is the
//! runner's (`session_runner::integration`).
//!
//! - **Starting it** ([`start_queued_integration`]): when the drain, or
//!   "Start now", reaches the row, it is claimed and handed to the runner
//!   with everything read before the claim.
//! - **Sending it back** ([`queue_for_integration`]): an integration that
//!   was stopped, failed or paused is never resumed where it stopped. The
//!   branch's worktree has been put back by then, and another session may
//!   have it. Resume, Retry and a follow-up message all put the row back
//!   on the queue instead, and the next attempt starts from the branch's
//!   tip at that time. A message for a session that is waiting is queued as
//!   a follow-up, which the integration prompt carries.
//!
//! Every way of resuming a session goes through `prepare_resume` or
//! `continue_resume_gate`, and both refuse a row in these phases
//! ([`direct_resume_refusal`]), so a path that does not know to come here
//! cannot run the session in its side worktree with the branch unlanded.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::independent::independent_mode_refusal;
use super::{
    resolve_branch_session_target, resolve_resume_acp_config_selection, resumable_agent_session_id,
    BranchSessionType, QueuedSessionClaim, QueuedSessionStart,
};
use crate::session_queue::KickSource;
use crate::session_runner;
use crate::session_runner::integration::IntegrationConfig;
use crate::store::{self, IndependentPhase, SessionStatus, Store};

/// Whether a session only runs again through its branch's queue: it has
/// implemented and not landed yet.
///
/// True in both integration phases whatever the status. A row stopped or
/// failed while integrating stays in the integrating phase until something
/// re-queues it.
pub(crate) fn integrates_through_queue(session: &store::Session) -> bool {
    matches!(
        session.independent_phase,
        Some(IndependentPhase::AwaitingIntegration | IndependentPhase::Integrating)
    )
}

/// Why a session cannot be resumed in place, if it cannot.
///
/// A session that has yet to land goes back through the queue (see the
/// module doc). One that has landed has nothing left in its side worktree
/// to continue from: its commits are on the branch, and a turn run in the
/// worktree would record that worktree's `HEAD` as the session's commit.
pub(super) fn direct_resume_refusal(session: &store::Session) -> Option<&'static str> {
    match session.independent_phase {
        Some(IndependentPhase::AwaitingIntegration | IndependentPhase::Integrating) => Some(
            "the session is landing its commits on the branch and runs again from the branch's \
             queue",
        ),
        Some(IndependentPhase::Integrated) => Some(
            "the session's commits have landed on the branch; start a new session to continue \
             the work",
        ),
        Some(IndependentPhase::Implementing) | None => None,
    }
}

/// What a queued integration is started with, read from the store alone.
///
/// The git identity and the follow-up message are added by the start,
/// which is where they can be waited for and given back.
pub(super) fn integration_config(
    store: &Arc<Store>,
    branch_id: &str,
    session: &store::Session,
    now_ms: i64,
    now: Instant,
) -> Result<IntegrationConfig, String> {
    let target = resolve_branch_session_target(store, branch_id)?;
    if let Some(refusal) = independent_mode_refusal(&target.branch) {
        return Err(refusal.to_string());
    }
    let main_worktree = store
        .get_workdir_for_branch(branch_id)
        .map_err(|e| e.to_string())?
        .map(|workdir| PathBuf::from(workdir.path))
        .ok_or_else(|| format!("No worktree for branch: {branch_id}"))?;
    let agent_session_id =
        resumable_agent_session_id(session.agent_id.as_deref()).ok_or_else(|| {
            format!(
                "Session {} has no agent conversation to land its commits with",
                session.id
            )
        })?;

    Ok(IntegrationConfig {
        session_id: session.id.clone(),
        branch_id: branch_id.to_string(),
        project_id: target.branch.project_id.clone(),
        branch_name: target.branch.branch_name.clone(),
        working_dir: PathBuf::from(&session.working_dir),
        main_worktree,
        commit_dir: target.working_dir,
        base_sha: session.independent_base_sha.clone(),
        agent_session_id,
        provider: session.provider.clone(),
        extra_env: Vec::new(),
        acp_config_selection: resolve_resume_acp_config_selection(store, session, None),
        queued_message: None,
        load_not_before: load_not_before(session, now_ms, now),
    })
}

/// When the session's harness can be expected to load its conversation
/// again, if that is still ahead.
///
/// Counted from the row's last write, which for a row that waits to
/// integrate is the end of its previous turn (the park) or something
/// later (a re-queue). Later only makes the wait longer than it has to be,
/// and the wait is bounded by the harness's settle time either way.
fn load_not_before(session: &store::Session, now_ms: i64, now: Instant) -> Option<Instant> {
    let settle = acp_client::session_reload_settle_time(session.provider.as_deref()?)?;
    let since_last_write = Duration::from_millis(
        u64::try_from(now_ms.saturating_sub(session.updated_at)).unwrap_or(0),
    );
    let remaining = settle.checked_sub(since_last_write)?;
    (!remaining.is_zero()).then(|| now + remaining)
}

/// Start the integration of a session whose turn on the queue has come:
/// claim the row and hand it to the runner
/// (`session_runner::integration::start_integration_session`).
///
/// Everything that can fail or wait without the row comes first, so a
/// failure there leaves the row queued for the drain's bounded retries.
/// The follow-up the user queued while the session waited is claimed just
/// before the row, because a follow-up is only claimable while its session
/// is not running, and is given back on every path that does not start.
/// Between the row's claim and the runner taking it nothing awaits (see
/// `QueuedSessionClaim::claim`).
///
/// The claim moves the row to `running` and to the integrating phase
/// together, so nothing here writes the phase.
pub(super) async fn start_queued_integration(
    store: Arc<Store>,
    registry: Arc<session_runner::SessionRegistry>,
    app_handle: tauri::AppHandle,
    branch_id: String,
    session: store::Session,
    claim: QueuedSessionClaim,
) -> Result<QueuedSessionStart, String> {
    let session_id = session.id.clone();
    let mut config = integration_config(
        &store,
        &branch_id,
        &session,
        store::now_timestamp(),
        Instant::now(),
    )?;
    config.extra_env = session_runner::git_identity_env_off_runtime().await;

    config.queued_message = store
        .claim_oldest_queued_session_message(&session_id)
        .map_err(|e| e.to_string())?;
    let release_follow_up = |why: Option<&str>| {
        if let Some(message) = config.queued_message.as_ref() {
            let _ = store.release_queued_session_message(&message.id, why);
        }
    };

    // Live from before the claim flips the row to `running` until the
    // runner has registered it (see `SessionRegistry::hold`).
    let _liveness = registry.hold(&session_id);

    let claimed = match claim.claim(&store) {
        Ok(claimed) => claimed,
        Err(error) => {
            release_follow_up(None);
            return Err(error);
        }
    };
    if claimed != QueuedSessionStart::Started {
        release_follow_up(None);
        return Ok(claimed);
    }

    log::info!(
        "[session_queue] session {session_id} on branch {branch_id} starts landing its commits"
    );
    session_runner::emit_session_running(
        &app_handle,
        &session_id,
        &branch_id,
        &config.project_id,
        BranchSessionType::Commit.as_str(),
    );
    Ok(QueuedSessionStart::from_runner(
        session_runner::integration::start_integration_session(config, store, app_handle, registry),
    ))
}

/// Send a session that has yet to land back to its branch's queue, with
/// `prompt` as a follow-up for the integration prompt to carry.
///
/// This is what Resume, Retry and a follow-up message do to a row
/// [`integrates_through_queue`] is true for:
///
/// - *Waiting on the queue*: only the message is queued.
/// - *Stopped, failed or paused*: the row goes back on the queue in the
///   waiting phase, and the branch is kicked.
/// - *Running*: refused. A live integration takes a message through its
///   connection, like any running session.
///
/// A prompt that is only the Resume button's is not a message: the
/// integration has a prompt of its own, so nothing is queued for it. That
/// makes a bare Resume the Retry.
///
/// Returns the follow-up it queued, if it queued one.
pub(crate) fn queue_for_integration<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    session: &store::Session,
    prompt: &str,
    image_ids: &[String],
) -> Result<Option<store::QueuedSessionMessage>, String> {
    let branch_id = session
        .branch_id
        .as_deref()
        .ok_or_else(|| format!("Session {} is not on a branch", session.id))?;
    match session.status {
        SessionStatus::Running | SessionStatus::Disconnected => {
            return Err(super::SESSION_ALREADY_RUNNING_ERROR.to_string());
        }
        SessionStatus::Completed => {
            return Err(format!("Session {} has nothing left to land", session.id));
        }
        SessionStatus::Queued
        | SessionStatus::Cancelled
        | SessionStatus::Error
        | SessionStatus::Paused => {}
    }

    let message = if carries_a_message(prompt, image_ids) {
        Some(
            store
                .add_queued_session_message_for_integration(
                    &session.id,
                    prompt,
                    image_ids,
                    Some(branch_id),
                )
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };

    // A row that is already waiting stays where it is in the queue. For the
    // rest this is the compare-and-set that decides between two requests:
    // the one that loses finds the row queued, which is what it wanted.
    let requeued = session.status != SessionStatus::Queued
        && store
            .requeue_independent_session_for_integration(&session.id)
            .map_err(|e| e.to_string())?;
    if requeued {
        log::info!(
            "[session_queue] session {} goes back on branch {branch_id}'s queue to land",
            session.id
        );
        announce_integration_requeued(store, app_handle, &session.id, branch_id);
    }
    Ok(message)
}

/// Whether a resume's prompt is something the user wrote, as opposed to
/// the fixed prompt every Resume button sends.
fn carries_a_message(prompt: &str, image_ids: &[String]) -> bool {
    let prompt = prompt.trim();
    !image_ids.is_empty()
        || !(prompt.is_empty() || prompt == crate::rate_limit_scheduler::AUTO_RETRY_RESUME_PROMPT)
}

/// Tell every client a session is back on its branch's queue to land, and
/// kick the branch so the queue reaches it.
pub(crate) fn announce_integration_requeued<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    session_id: &str,
    branch_id: &str,
) {
    let project_id = store
        .get_branch(branch_id)
        .ok()
        .flatten()
        .map(|branch| branch.project_id);
    session_runner::integration::announce_requeued(app_handle, session_id, branch_id, project_id);
    crate::session_queue::kick(app_handle, branch_id, KickSource::IntegrationRequeued);
}

#[cfg(test)]
mod tests;
