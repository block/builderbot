//! "Start in parallel": turning a commit session that is waiting on its
//! branch's queue into an independent one, and starting it at once.
//!
//! The mode of a commit session is otherwise chosen when it is created
//! ([`CommitMode`](super::CommitMode)). A serial session that was queued
//! behind the branch's other work has not touched the branch's worktree
//! yet, so nothing is lost by having it implement in a side worktree of its
//! own instead: it stops waiting its turn, starts beside whatever the branch
//! is doing, and lands through the queue like any independent session.
//!
//! The conversion and the claim of the start are one write
//! (`Store::claim_queued_session_as_independent`), made under the branch's
//! launch lock after the checks that decide it ([`claim_conversion`]). That
//! is the lock the drain's claim, "Start now" and every new start take, so
//! the row cannot also be claimed as a serial session, and the parallel cap
//! cannot be overshot. A conversion that is refused has written nothing:
//! the session is still a serial one, queued where it was.
//!
//! From the claim on, the session is started by the path a queued
//! implementation takes when the drain claims it
//! (`independent::start_queued_implementation`): the same side worktree,
//! the same prompt paragraph, the task the row was queued with.
//!
//! Only a session that has never started is taken ([`ensure_convertible`]).
//! One that launch resume put back on the queue with its conversation has
//! work in the branch's worktree that a side worktree would not have.

use std::sync::Arc;

use super::independent::{
    self, independent_mode_availability, independent_mode_refusal, IndependentModeAvailability,
    ONLY_A_COMMIT_SESSION_RUNS_IN_PARALLEL,
};
use super::{
    branch_session_start_waits_for_provisioning, explicit_provider_id,
    independent_implement_cap_message, independent_implement_slot_free, queued_start_kind,
    resolve_branch_session_schedule, BranchSessionLink, BranchSessionScheduleKind,
    QueuedSessionClaim, QueuedSessionStart, QueuedStartKind, BRANCH_STILL_BEING_SET_UP,
};
use crate::session_runner;
use crate::store::{self, Store};

/// What a converting claim writes on the row beside the phase, and what it
/// expects to find there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Conversion {
    /// The `agent_id` the row was read with and judged by
    /// ([`ensure_convertible`]). The write takes the row only while it still
    /// has it.
    expected_agent_id: Option<String>,
    /// The harness that was checked for the mode, pinned on the row so that
    /// it is the one that runs.
    provider: String,
}

/// A conversion that has passed its first look and is ready to be claimed.
pub(super) struct PreparedConversion {
    /// The row as it was read, with the provider it will run on.
    pub(super) session: store::Session,
    pub(super) provider: String,
    /// The claim that converts the row and takes it. See
    /// [`claim_conversion`] for what it re-checks.
    pub(super) claim: QueuedSessionClaim,
}

/// What a session that has already been started is told.
pub(super) const ALREADY_STARTED: &str =
    "This session has already started in the branch's worktree";

/// What a session that is independent already is told.
pub(super) const ALREADY_INDEPENDENT: &str = "This session already runs in parallel";

/// What a session that ran before, and waits on the queue to be resumed, is
/// told.
pub(super) const ALREADY_RAN: &str =
    "This session has already run in the branch's worktree and will resume there, so it cannot \
     be moved to a worktree of its own";

/// What a session is told when its row changed between the checks and the
/// write. Nothing was written.
pub(super) const CHANGED_UNDER_CONVERSION: &str =
    "This session changed while it was being started in parallel; nothing was changed";

/// Whether `session` is a row "Start in parallel" may take: a commit
/// session of `branch_id` that is waiting on the queue as a serial session
/// and has never started.
///
/// Each refusal is an error with the reason, because the user asked for
/// this row. What is refused:
///
/// - a session that is independent already, in any phase;
/// - a row that is not `queued`: the drain or "Start now" has it, or it was
///   cancelled;
/// - a note, a review, or a pipeline (rebase, squash, push, pull), which
///   make no commit of their own to land;
/// - a row with a conversation to resume ([`QueuedStartKind::Resume`]):
///   launch resume put it back on the queue after a quit cut its run short,
///   and what it did so far is in the branch's worktree.
pub(super) fn ensure_convertible(
    store: &Store,
    branch_id: &str,
    session: &store::Session,
) -> Result<(), String> {
    let session_id = &session.id;
    // The phase first: an independent session is told so in whatever state
    // it is, not that it started in a worktree it never worked in.
    if session.independent_phase.is_some() {
        return Err(ALREADY_INDEPENDENT.to_string());
    }
    match session.status {
        store::SessionStatus::Queued => {}
        store::SessionStatus::Running | store::SessionStatus::Disconnected => {
            return Err(ALREADY_STARTED.to_string());
        }
        store::SessionStatus::Completed
        | store::SessionStatus::Error
        | store::SessionStatus::Cancelled
        | store::SessionStatus::Paused => {
            return Err(format!("Session {session_id} is no longer queued"));
        }
    }
    match resolve_branch_session_schedule(store, branch_id, session)? {
        BranchSessionLink::Scheduled(schedule)
            if schedule.kind == BranchSessionScheduleKind::Commit => {}
        BranchSessionLink::Scheduled(_) => {
            return Err(ONLY_A_COMMIT_SESSION_RUNS_IN_PARALLEL.to_string());
        }
        BranchSessionLink::OtherBranch => {
            return Err(format!(
                "Session {session_id} does not belong to branch {branch_id}"
            ));
        }
        BranchSessionLink::Unlinked => {
            return Err(format!("Session {session_id} has no linked artifact"));
        }
    }
    if let QueuedStartKind::Resume { .. } = queued_start_kind(session) {
        return Err(ALREADY_RAN.to_string());
    }
    Ok(())
}

/// Whether the branch could start one more implementation this moment: it
/// is not being transferred, it has somewhere to run, and a parallel slot
/// is free. The reason when it could not.
///
/// "Start in parallel" starts the session at once or not at all, so a
/// branch that would only queue it refuses it. A session left `queued` in
/// the implementing phase would be a conversion the user did not see
/// happen.
fn ensure_branch_can_start_an_implementation(store: &Store, branch_id: &str) -> Result<(), String> {
    crate::project_transfer::ensure_branch_not_transferring(branch_id)?;
    if branch_session_start_waits_for_provisioning(store, branch_id)? {
        return Err(BRANCH_STILL_BEING_SET_UP.to_string());
    }
    if !independent_implement_slot_free(store, branch_id)? {
        return Err(independent_implement_cap_message());
    }
    Ok(())
}

/// The first look at a "Start in parallel": the row, the branch and the
/// harness, and the claim to make if they allow it.
///
/// Everything here is checked again by the claim, under the branch's launch
/// lock, except the harness. That is decided here, by what a new
/// independent start is decided by (`independent_mode_availability`): the
/// row's own provider, else the one the caller named, else the first one
/// installed, which is the one a session without a provider runs on. The
/// claim pins the answer on the row.
///
/// `first_installed` probes the known agents through login shells, so this
/// belongs on a blocking thread.
pub(super) fn prepare_conversion(
    store: &Store,
    branch_id: &str,
    session_id: &str,
    provider: Option<String>,
    first_installed: impl FnOnce() -> Option<String>,
) -> Result<PreparedConversion, String> {
    let mut session = store
        .get_session(session_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Session not found: {session_id}"))?;
    ensure_convertible(store, branch_id, &session)?;

    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
    let requested = explicit_provider_id(session.provider.as_deref())
        .or_else(|| explicit_provider_id(provider.as_deref()));
    let provider =
        match independent_mode_availability(&branch, requested.as_deref(), first_installed) {
            IndependentModeAvailability::Available { provider } => provider,
            IndependentModeAvailability::Unavailable(reason) => return Err(reason),
        };

    // An early answer for the common refusals. The claim asks again.
    ensure_branch_can_start_an_implementation(store, branch_id)?;

    let claim = QueuedSessionClaim::converting(
        branch_id,
        session_id,
        Conversion {
            expected_agent_id: session.agent_id.clone(),
            provider: provider.clone(),
        },
    );
    // The provider and the phase the claim will leave on the row, for the
    // start that follows. The claim also writes where the session works.
    session.provider = Some(provider.clone());
    session.independent_phase = Some(store::IndependentPhase::Implementing);
    Ok(PreparedConversion {
        session,
        provider,
        claim,
    })
}

/// Convert the row and claim its start: the body of a converting
/// [`QueuedSessionClaim`]. Callers hold the branch's launch lock.
///
/// Under the lock the row and the branch are read again, since the first
/// look awaited before getting here: the row is still a queued serial
/// commit session that has never started, the branch is local, not being
/// transferred and set up, and a parallel slot is free. The write that
/// follows is one statement, which also refuses a row that changed.
///
/// Any refusal is an `Err` with the reason, and has written nothing.
pub(super) fn claim_conversion(
    store: &Store,
    branch_id: &str,
    session_id: &str,
    conversion: &Conversion,
) -> Result<(), String> {
    let session = store
        .get_session(session_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Session not found: {session_id}"))?;
    ensure_convertible(store, branch_id, &session)?;

    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
    if let Some(refusal) = independent_mode_refusal(&branch) {
        return Err(refusal.to_string());
    }
    ensure_branch_can_start_an_implementation(store, branch_id)?;

    // Where the session will work, written with the phase: the row is
    // `running` there from this write on, before its worktree exists.
    let working_dir = independent::implementation_working_dir(store, branch_id, session_id)?;
    let claimed = store
        .claim_queued_session_as_independent(
            session_id,
            conversion.expected_agent_id.as_deref(),
            &conversion.provider,
            &working_dir,
        )
        .map_err(|e| e.to_string())?;
    if claimed {
        Ok(())
    } else {
        Err(CHANGED_UNDER_CONVERSION.to_string())
    }
}

/// Turn a queued serial commit session into an independent one and start
/// it now, beside whatever its branch is doing.
///
/// Every refusal is an error with the reason, and leaves the session as it
/// was: a serial session, queued in its place. An error is not always a
/// refusal. A start that fails after the claim (the row could not be
/// marked as this start's) has converted the session already, and ends it
/// as a failed independent session in the implementing phase, with the
/// reason on its row as well.
///
/// Runs on its own task, as "Start now" does and for the same reason: it
/// claims the row, and the request future asking for it may be dropped at
/// any await.
pub async fn start_queued_session_in_parallel_for_branch(
    store: Arc<Store>,
    registry: Arc<session_runner::SessionRegistry>,
    app_handle: tauri::AppHandle,
    branch_id: String,
    session_id: String,
    provider: Option<String>,
) -> Result<(), String> {
    tauri::async_runtime::spawn(convert_and_start(
        store, registry, app_handle, branch_id, session_id, provider,
    ))
    .await
    .unwrap_or_else(|e| Err(format!("Start task failed: {e}")))
}

/// The conversion itself; see [`start_queued_session_in_parallel_for_branch`].
async fn convert_and_start(
    store: Arc<Store>,
    registry: Arc<session_runner::SessionRegistry>,
    app_handle: tauri::AppHandle,
    branch_id: String,
    session_id: String,
    provider: Option<String>,
) -> Result<(), String> {
    // As for the drain and "Start now": a shutdown must not claim a row and
    // spawn an agent that `app.exit(0)` would orphan.
    if crate::app_lifecycle::is_quitting(&app_handle) {
        return Err("Staged is quitting".to_string());
    }

    // The harness check may look for the installed agents through login
    // shells, so the first look runs on the blocking pool.
    let prepared = {
        let store = Arc::clone(&store);
        let branch_id = branch_id.clone();
        tauri::async_runtime::spawn_blocking(move || {
            prepare_conversion(
                &store,
                &branch_id,
                &session_id,
                provider,
                independent::first_installed_provider,
            )
        })
        .await
        .map_err(|e| format!("Failed to check the session: {e}"))??
    };

    // The path a queued implementation takes when the drain claims it. The
    // claim it makes is the converting one, so the row is converted and
    // taken in one step, and nothing awaits between that and the handoff.
    let started = independent::start_queued_implementation(
        store,
        registry,
        app_handle.clone(),
        branch_id.clone(),
        prepared.session,
        Some(prepared.provider),
        prepared.claim,
    )
    .await?;
    if started != QueuedSessionStart::Started {
        // A converting claim starts the row or fails with its reason.
        return Err(CHANGED_UNDER_CONVERSION.to_string());
    }

    // The session has left the line for the branch's worktree. A row that
    // was held behind it there may be able to start.
    crate::session_queue::kick(
        &app_handle,
        &branch_id,
        crate::session_queue::KickSource::ConvertedToIndependent,
    );
    Ok(())
}

#[cfg(test)]
mod tests;
