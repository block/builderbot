//! What an armed wake-up should do now, decided from rows alone.
//!
//! Everything here is a pure function of a store snapshot, the launch-resume
//! facts and the clock, so the rules are testable without a runner. The
//! service ([`super`]) is level-triggered: it calls [`decide`] on the current
//! rows every time something may have changed and never depends on having
//! seen a particular transition.

use crate::launch_resume::AnswerGate;
use crate::store::{CompletionReason, Session, SessionStatus, WakeupMode, WakeupSnapshot};

/// The check-in a wake-up gets when its caller names none, and the range a
/// named one is held to. The floor bounds what an agent that re-arms at
/// every check-in can cost; the ceiling keeps a forgotten wake-up from
/// waiting longer than a day in silence.
pub(crate) const DEFAULT_CHECK_IN_MINUTES: u32 = 240;
pub(crate) const MIN_CHECK_IN_MINUTES: u32 = 30;
pub(crate) const MAX_CHECK_IN_MINUTES: u32 = 1440;

/// When (ms) a wake-up armed at `now` checks in, for the minutes its caller
/// asked for.
pub(crate) fn check_in_at(now: i64, minutes: Option<u32>) -> i64 {
    let minutes = minutes
        .unwrap_or(DEFAULT_CHECK_IN_MINUTES)
        .clamp(MIN_CHECK_IN_MINUTES, MAX_CHECK_IN_MINUTES);
    now + i64::from(minutes) * 60_000
}

/// Whether a target session has ended, as a wake-up counts it.
///
/// Ended is `completed`, `cancelled`, `error`, or a row that no longer
/// exists, with two exceptions where a terminal status is not the end:
///
/// - `error` with reason `detached` is the dead-owner sweep's claim on a
///   remote session it is still collecting; it settles to `completed` or a
///   real failure later (`Store::finish_detached_recovery`).
/// - A row an app quit ended is not ended while launch resume may still
///   restart it ([`AnswerGate::awaits_answer`]).
///
/// `queued`, `running`, `disconnected` and `paused` are not ended. Some of
/// those never move by themselves (a paused session waiting for a manual
/// resume, a queued row behind a stuck branch); the check-in is what covers
/// them.
pub(crate) fn target_ended(target: Option<&Session>, gate: &AnswerGate) -> bool {
    let Some(session) = target else {
        return true;
    };
    match session.status {
        SessionStatus::Queued
        | SessionStatus::Running
        | SessionStatus::Disconnected
        | SessionStatus::Paused => false,
        SessionStatus::Completed => true,
        SessionStatus::Cancelled => !gate.awaits_answer(session),
        SessionStatus::Error => {
            session.completion_reason != Some(CompletionReason::Detached)
                && !gate.awaits_answer(session)
        }
    }
}

/// Whether the wake-up's condition holds for these targets.
pub(crate) fn condition_met(
    mode: WakeupMode,
    targets: &[Option<Session>],
    gate: &AnswerGate,
) -> bool {
    let mut ended = targets
        .iter()
        .map(|target| target_ended(target.as_ref(), gate));
    match mode {
        WakeupMode::All => ended.all(|ended| ended),
        WakeupMode::Any => ended.any(|ended| ended),
    }
}

/// What the waiting session's own row says about delivering to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitingSession {
    /// Its last turn finished and nothing is running: a wake-up can be
    /// delivered.
    Idle,
    /// It is mid-turn, or will run again without anyone asking (a rate-limit
    /// pause, a row the quit ended that launch resume may restart). The
    /// wake-up stays armed and is looked at again when the row moves.
    Busy,
    /// It was stopped or it failed. A wake-up belongs to a healthy, idle
    /// session, so this one is removed: nothing further happens until the
    /// user says so.
    Stopped,
}

/// Classify the waiting session's row.
///
/// `completed` is idle, except with reason `hold_stopped`: that is a turn
/// whose wait on background work was cut short by a Stop or by the agent
/// process exiting, and either way the user has to decide what happens next.
///
/// `cancelled` and `error` are stopped, except with reason `app_quit`: a
/// quit is not the user stopping the session, and the wake-up fires after
/// the session's next successful turn, however that turn starts. `error`
/// with reason `detached` waits too; it is a claim, not an outcome.
pub(crate) fn waiting_session_state(session: &Session) -> WaitingSession {
    let reason = session.completion_reason.as_ref();
    match session.status {
        SessionStatus::Completed => match reason {
            Some(CompletionReason::HoldStopped) => WaitingSession::Stopped,
            _ => WaitingSession::Idle,
        },
        SessionStatus::Queued
        | SessionStatus::Running
        | SessionStatus::Disconnected
        | SessionStatus::Paused => WaitingSession::Busy,
        SessionStatus::Cancelled => match reason {
            Some(CompletionReason::AppQuit) => WaitingSession::Busy,
            _ => WaitingSession::Stopped,
        },
        SessionStatus::Error => match reason {
            Some(CompletionReason::AppQuit | CompletionReason::Detached) => WaitingSession::Busy,
            _ => WaitingSession::Stopped,
        },
    }
}

/// Why a wake-up is being delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeReason {
    /// Its condition holds.
    TargetsEnded,
    /// Its check-in time passed with the condition unmet.
    CheckIn,
}

/// What to do with an armed wake-up now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Leave it armed.
    Wait,
    /// Remove it without waking the session, for the reason given (logged).
    Drop(&'static str),
    /// Wake the session.
    Fire(WakeReason),
}

/// Why an armed wake-up should be removed without waking its session, when
/// it should be.
///
/// The one statement of that rule. A pass applies it to every armed row
/// ([`decide`]), which covers every way a session can end: its own run, a
/// Stop with no run to hear it, a sweep, another Staged process. The runner
/// applies it to the session whose run it has just ended
/// (`super::run_ended`), so the row is gone by the time that run's end is
/// announced rather than a pass later.
pub(crate) fn drop_reason(snapshot: &WakeupSnapshot) -> Option<&'static str> {
    let Some(session) = snapshot.session.as_ref() else {
        return Some("its session no longer exists");
    };
    if snapshot.wakeup.targets.is_empty() {
        return Some("it names no sessions to wait on");
    }
    (waiting_session_state(session) == WaitingSession::Stopped)
        .then_some("its session was stopped or failed")
}

/// Decide for one wake-up, from its snapshot.
///
/// A queued follow-up goes first: the user's message is delivered when the
/// session's turn ends, that turn's end is a status write, and the wake-up
/// is decided again then. Nothing is ever steered into a live turn.
pub(crate) fn decide(snapshot: &WakeupSnapshot, gate: &AnswerGate, now: i64) -> Decision {
    if let Some(why) = drop_reason(snapshot) {
        return Decision::Drop(why);
    }
    // `drop_reason` answers for a missing session; what is left is idle or
    // busy.
    let idle = snapshot
        .session
        .as_ref()
        .is_some_and(|session| waiting_session_state(session) == WaitingSession::Idle);
    if !idle || snapshot.has_queued_message {
        return Decision::Wait;
    }
    if condition_met(snapshot.wakeup.mode, &snapshot.targets, gate) {
        return Decision::Fire(WakeReason::TargetsEnded);
    }
    match snapshot.wakeup.check_in_at {
        Some(check_in_at) if now >= check_in_at => Decision::Fire(WakeReason::CheckIn),
        _ => Decision::Wait,
    }
}
