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
/// `completed` is idle whatever its reason, `hold_stopped` included. That
/// reason is recorded for a Stop during a turn's wait on background work and
/// also for the agent process exiting under that wait, which the runner
/// treats as a healthy end; and a Stop that lands while a finished turn is
/// being recorded leaves `turn_complete`. So a `completed` row cannot say
/// whether the user stopped the session. The runner can, and tells
/// [`drop_reason`].
///
/// `cancelled` and `error` are stopped, except with reason `app_quit`: a
/// quit is not the user stopping the session, and the wake-up fires after
/// the session's next successful turn, however that turn starts. `error`
/// with reason `detached` waits too; it is a claim, not an outcome.
pub(crate) fn waiting_session_state(session: &Session) -> WaitingSession {
    let reason = session.completion_reason.as_ref();
    match session.status {
        SessionStatus::Completed => WaitingSession::Idle,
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
/// The one statement of that rule: the wake-up goes when its session is
/// gone, when it names nothing to wait on, when the user stopped the run
/// that has just ended, and when the session's row says it was stopped or
/// it failed.
///
/// A pass applies it to every armed row ([`decide`]), which covers every way
/// a session can end: its own run, a Stop with no run to hear it, a sweep,
/// another Staged process. A pass has rows alone to go by, so it passes
/// `stop_requested: false`.
///
/// The runner applies it to the session whose run it has just ended
/// (`super::run_ended`), with `stop_requested` saying whether the user asked
/// for that run to stop. It is the only caller that knows. A Stop that lands
/// after the turn's work is done is recorded as `completed`, so that the
/// turn keeps what it earned, and the row then reads like any finished turn
/// ([`waiting_session_state`]). The runner's call also means the wake-up is
/// gone by the time the run's end is announced, not a pass later.
pub(crate) fn drop_reason(snapshot: &WakeupSnapshot, stop_requested: bool) -> Option<&'static str> {
    let Some(session) = snapshot.session.as_ref() else {
        return Some("its session no longer exists");
    };
    if snapshot.wakeup.targets.is_empty() {
        return Some("it names no sessions to wait on");
    }
    if stop_requested {
        return Some("its session was stopped");
    }
    (waiting_session_state(session) == WaitingSession::Stopped)
        .then_some("its session was stopped or failed")
}

/// Whether the wake-up's check-in is held back by the launch offer: one of
/// its targets is a session the quit ended whose answer is still to come in
/// this process, and the launch is recent enough for that to be waited for
/// ([`AnswerGate::holds_check_in`]). The answer raises the status signal, so
/// the check-in is looked at again as soon as it is given.
fn check_in_held(snapshot: &WakeupSnapshot, gate: &AnswerGate, now: i64) -> bool {
    snapshot
        .targets
        .iter()
        .flatten()
        .any(|target| gate.holds_check_in(target, now))
}

/// How long a follow-up counts as being sent after it was claimed for
/// sending.
///
/// A claim is held for the preparation of the resume that carries the
/// message, which for a session that can arm a wake-up is a few store reads,
/// and it ends by itself: the message is sent and the session is `running`,
/// or the send fails and the message goes back to `queued`. A claim older
/// than this is not a send in flight. Its owner hung, or was another Staged
/// process that died, and nothing releases it before the next launch
/// (`session_runner::recover_stale_queued_session_messages`).
pub(crate) const SEND_IN_FLIGHT_MS: i64 = 2 * 60_000;

/// Whether a follow-up of the waiting session is being sent right now: it
/// was claimed for sending within [`SEND_IN_FLIGHT_MS`].
fn message_being_sent(snapshot: &WakeupSnapshot, now: i64) -> bool {
    snapshot
        .message_claimed_at
        .is_some_and(|claimed_at| now - claimed_at < SEND_IN_FLIGHT_MS)
}

/// Decide for one wake-up, from its snapshot.
///
/// Nothing is ever steered into a live turn: a wake-up waits while its
/// session is anything but idle.
///
/// A queued follow-up goes first: the user's message is delivered when the
/// session's turn ends, that turn's end is a status write, and the wake-up
/// is decided again then. That holds until the check-in time and no longer.
/// A follow-up can be left queued with nothing to send it (its drain failed,
/// or a late Stop skipped it, and a project session has no branch queue to
/// kick it later), and a wake-up waiting behind it would wait for good. From
/// the check-in time on the wake-up is delivered anyway, and the end of the
/// turn it starts drains the follow-up.
///
/// A follow-up that is being sent holds the wake-up whatever the time
/// ([`message_being_sent`]). Its resume is about to claim the session, and a
/// wake-up delivered then would race it for the row: one of the two loses,
/// and when it is the message, the user sees it fail and it goes a turn
/// late. The send settles within moments, into a running session or a
/// queued message, and the wake-up is decided on that. Only a recent claim
/// counts, so a message left `sending` by a send that never finished is a
/// queued one here, and holds nothing past the check-in.
///
/// A check-in reports sessions that have not ended, so it is held while the
/// launch offer may still restart one of them ([`check_in_held`]).
pub(crate) fn decide(snapshot: &WakeupSnapshot, gate: &AnswerGate, now: i64) -> Decision {
    if let Some(why) = drop_reason(snapshot, false) {
        return Decision::Drop(why);
    }
    // `drop_reason` answers for a missing session; what is left is idle or
    // busy.
    let idle = snapshot
        .session
        .as_ref()
        .is_some_and(|session| waiting_session_state(session) == WaitingSession::Idle);
    if !idle || message_being_sent(snapshot, now) {
        return Decision::Wait;
    }
    let check_in_due = snapshot
        .wakeup
        .check_in_at
        .is_some_and(|check_in_at| now >= check_in_at);
    if condition_met(snapshot.wakeup.mode, &snapshot.targets, gate) {
        return if snapshot.has_queued_message && !check_in_due {
            Decision::Wait
        } else {
            Decision::Fire(WakeReason::TargetsEnded)
        };
    }
    if check_in_due && !check_in_held(snapshot, gate, now) {
        Decision::Fire(WakeReason::CheckIn)
    } else {
        Decision::Wait
    }
}
