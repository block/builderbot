//! Arming and clearing a wake-up on request.
//!
//! This is the body of the tool a session uses to ask for a wake-up
//! (`wake_when_repo_sessions_end`, in `project_mcp::wake`), and of the
//! command a client uses to stop one (`commands::cancel_session_wakeup`).

use std::collections::HashSet;

use crate::launch_resume::AnswerGate;
use crate::project_mcp::wakeup_target::handle_for_target;
use crate::store::{SessionWakeup, Store, StoreError, WakeupMode, WakeupTarget};

use super::evaluate::{self, condition_met};
use super::message::{summarize_targets, TargetSummary};

/// How many sessions one wake-up may wait on. Far above what a project
/// session starts at once; a bound so that a row, and the message built
/// from it, stay small.
pub(crate) const MAX_TARGETS: usize = 32;

/// A session's request to be woken.
#[derive(Debug, Clone)]
pub(crate) struct WakeupRequest {
    /// The session asking, which is the one that will be resumed.
    pub(crate) session_id: String,
    pub(crate) mode: WakeupMode,
    /// The sessions to wait on. Empty to stop waiting.
    pub(crate) targets: Vec<WakeupTarget>,
    /// Minutes until the check-in; `None` for the default. Held to the
    /// range in [`evaluate`].
    pub(crate) check_in_after_minutes: Option<u32>,
}

/// What [`arm`] did with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArmOutcome {
    /// The wake-up is armed, in place of any earlier one for the session.
    /// `sessions` is each target as it was when the row was written.
    Armed {
        wakeup: SessionWakeup,
        sessions: Vec<TargetSummary>,
    },
    /// The condition already held, so nothing is armed and no turn will be
    /// started: the caller has its answer in `sessions` and acts on it in
    /// the turn it is in. An earlier wake-up for the session is gone.
    AlreadySatisfied { sessions: Vec<TargetSummary> },
    /// The request named no sessions: the session's wake-up, if it had one,
    /// was removed.
    Cleared { was_armed: bool },
}

/// Arm the wake-up `request` describes, replacing the session's earlier one.
///
/// The condition is evaluated and the row written in one store transaction
/// (`Store::arm_session_wakeup_unless`), so a target that ends while this
/// runs is not missed: it is either seen here, and reported as
/// [`ArmOutcome::AlreadySatisfied`], or ends with the row in place and is
/// seen by the next pass.
///
/// Every target that still exists must have been started by the requesting
/// session (`sessions.parent_session_id`); a handle for someone else's
/// session is refused, and the earlier wake-up is left as it was. The error
/// names the handle, which is what the caller knows the session by. A target
/// that no longer exists cannot be checked and counts as ended.
///
/// `gate` is the launch-resume state to judge quit-ended targets by
/// (`launch_resume::answer_gate`), taken before the call.
pub(crate) fn arm(
    store: &Store,
    gate: &AnswerGate,
    request: WakeupRequest,
    now: i64,
) -> Result<ArmOutcome, String> {
    let WakeupRequest {
        session_id,
        mode,
        targets,
        check_in_after_minutes,
    } = request;
    if targets.is_empty() {
        return clear(store, &session_id).map(|was_armed| ArmOutcome::Cleared { was_armed });
    }

    // A session named twice is waited on once.
    let mut seen = HashSet::new();
    let targets: Vec<WakeupTarget> = targets
        .into_iter()
        .filter(|target| seen.insert(target.session_id.clone()))
        .collect();
    if targets.len() > MAX_TARGETS {
        return Err(format!(
            "A wake-up can wait on at most {MAX_TARGETS} sessions; {} were given",
            targets.len()
        ));
    }

    let wakeup = SessionWakeup {
        session_id,
        mode,
        targets,
        check_in_at: Some(evaluate::check_in_at(now, check_in_after_minutes)),
        created_at: now,
    };
    let arming = store
        .arm_session_wakeup_unless(&wakeup, |sessions| {
            for (target, session) in wakeup.targets.iter().zip(sessions) {
                let owned = session.as_ref().map_or(true, |session| {
                    session.parent_session_id.as_deref() == Some(wakeup.session_id.as_str())
                });
                if !owned {
                    let handle =
                        handle_for_target(target).unwrap_or_else(|_| target.session_id.clone());
                    return Err(StoreError(format!(
                        "`{handle}` was not started by this session, so it cannot be waited on"
                    )));
                }
            }
            Ok(condition_met(wakeup.mode, sessions, gate))
        })
        .map_err(|e| e.to_string())?;

    let sessions = summarize_targets(store, &wakeup.targets, &arming.targets, gate);
    Ok(if arming.armed {
        // The caller is about to end its turn, and the sessions it waits on
        // may not be running in this process, or at all. The wake-up is work
        // due later, on a timer: keep macOS from throttling the process
        // until a pass finds no wake-up armed.
        crate::process_activity::wakeup_armed();
        ArmOutcome::Armed { wakeup, sessions }
    } else {
        ArmOutcome::AlreadySatisfied { sessions }
    })
}

/// Remove the session's wake-up without waking it. Returns whether it had
/// one.
pub(crate) fn clear(store: &Store, session_id: &str) -> Result<bool, String> {
    store
        .delete_session_wakeup(session_id)
        .map_err(|e| e.to_string())
}
