//! The rules: what counts as ended, when a condition holds, and what an
//! armed wake-up should do.

use super::super::evaluate::{
    check_in_at, condition_met, decide, drop_reason, target_ended, waiting_session_state, Decision,
    WaitingSession, WakeReason, DEFAULT_CHECK_IN_MINUTES, MAX_CHECK_IN_MINUTES,
    MIN_CHECK_IN_MINUTES, SEND_IN_FLIGHT_MS,
};
use super::{quit_ended_row, row};
use crate::launch_resume::AnswerGate;
use crate::store::{
    CompletionReason, Session, SessionStatus, SessionWakeup, WakeupArtifactKind, WakeupMode,
    WakeupSnapshot, WakeupTarget,
};

const MINUTE: i64 = 60_000;

fn answered() -> AnswerGate {
    AnswerGate::all_answered()
}

fn completed() -> Option<Session> {
    Some(row(
        SessionStatus::Completed,
        Some(CompletionReason::TurnComplete),
    ))
}

fn running() -> Option<Session> {
    Some(row(SessionStatus::Running, None))
}

/// A snapshot of a wake-up armed at 1 000 that checks in at 10 000, for an
/// idle session.
fn snapshot(mode: WakeupMode, targets: Vec<Option<Session>>) -> WakeupSnapshot {
    WakeupSnapshot {
        wakeup: SessionWakeup {
            session_id: "waiting".to_string(),
            mode,
            targets: (0..targets.len())
                .map(|i| WakeupTarget {
                    session_id: format!("target-{i}"),
                    artifact_kind: WakeupArtifactKind::Note,
                    artifact_id: format!("note-{i}"),
                })
                .collect(),
            check_in_at: Some(10_000),
            created_at: 1_000,
        },
        session: completed(),
        targets,
        has_queued_message: false,
        message_claimed_at: None,
    }
}

// =============================================================================
// Ended
// =============================================================================

#[test]
fn only_a_finished_status_or_a_missing_row_is_ended() {
    let cases = [
        (SessionStatus::Queued, None, false),
        (SessionStatus::Running, None, false),
        (SessionStatus::Disconnected, None, false),
        (
            SessionStatus::Paused,
            Some(CompletionReason::RateLimited),
            false,
        ),
        (
            SessionStatus::Completed,
            Some(CompletionReason::TurnComplete),
            true,
        ),
        (
            SessionStatus::Completed,
            Some(CompletionReason::HoldStopped),
            true,
        ),
        (
            SessionStatus::Cancelled,
            Some(CompletionReason::Interrupted),
            true,
        ),
        (
            SessionStatus::Cancelled,
            Some(CompletionReason::ProjectSessionInterrupted),
            true,
        ),
        (SessionStatus::Error, Some(CompletionReason::Crashed), true),
        (
            SessionStatus::Error,
            Some(CompletionReason::RemoteAgentLost),
            true,
        ),
        (SessionStatus::Error, None, true),
    ];
    for (status, reason, ended) in cases {
        let session = row(status.clone(), reason.clone());
        assert_eq!(
            target_ended(Some(&session), &answered()),
            ended,
            "{status:?} / {reason:?}"
        );
    }
    // A deleted session will never report anything else.
    assert!(target_ended(None, &answered()));
}

/// `error`/`detached` is the sweep's claim on a session it is still
/// collecting, not an outcome.
#[test]
fn a_detached_session_has_not_ended_until_it_settles() {
    let mut session = row(SessionStatus::Error, Some(CompletionReason::Detached));
    assert!(!target_ended(Some(&session), &answered()));

    session.status = SessionStatus::Completed;
    session.completion_reason = Some(CompletionReason::TurnComplete);
    assert!(target_ended(Some(&session), &answered()));
}

#[test]
fn a_quit_ended_session_has_not_ended_until_its_offer_is_answered() {
    for status in [SessionStatus::Cancelled, SessionStatus::Error] {
        let session = quit_ended_row(status.clone(), 500);

        // The offer covering it is unanswered: the marker is behind the row.
        let unanswered = AnswerGate::new(499, []);
        assert!(!target_ended(Some(&session), &unanswered), "{status:?}");

        // Answered, and this session was not one the answer restarts.
        let handled = AnswerGate::new(500, []);
        assert!(target_ended(Some(&session), &handled), "{status:?}");

        // Answered, and the restart of this session has not happened yet.
        let restarting = AnswerGate::new(500, [session.id.clone()]);
        assert!(!target_ended(Some(&session), &restarting), "{status:?}");

        // Someone else's restart does not hold this one back.
        let other = AnswerGate::new(500, ["another".to_string()]);
        assert!(target_ended(Some(&session), &other), "{status:?}");
    }
}

/// Launch resume offers a row by its branch; a quit-ended row with none is
/// never offered, so there is no answer to wait for.
#[test]
fn a_quit_ended_row_off_any_branch_is_ended() {
    let mut session = quit_ended_row(SessionStatus::Cancelled, 500);
    session.branch_id = None;
    assert!(target_ended(Some(&session), &AnswerGate::new(0, [])));
}

// =============================================================================
// The condition
// =============================================================================

#[test]
fn all_needs_every_target_and_any_needs_one() {
    let gate = answered();
    let none = vec![running(), running()];
    let some = vec![completed(), running()];
    let every = vec![completed(), None];

    assert!(!condition_met(WakeupMode::All, &none, &gate));
    assert!(!condition_met(WakeupMode::All, &some, &gate));
    assert!(condition_met(WakeupMode::All, &every, &gate));

    assert!(!condition_met(WakeupMode::Any, &none, &gate));
    assert!(condition_met(WakeupMode::Any, &some, &gate));
    assert!(condition_met(WakeupMode::Any, &every, &gate));
}

#[test]
fn a_target_that_is_not_ended_yet_holds_all_back_whatever_the_reason() {
    let unanswered = AnswerGate::new(0, []);
    let quit_ended = Some(quit_ended_row(SessionStatus::Cancelled, 500));
    let detached = Some(row(SessionStatus::Error, Some(CompletionReason::Detached)));
    let paused = Some(row(
        SessionStatus::Paused,
        Some(CompletionReason::RateLimited),
    ));
    for waiting_on in [quit_ended, detached, paused] {
        let targets = vec![completed(), waiting_on];
        assert!(!condition_met(WakeupMode::All, &targets, &unanswered));
        // The one that did end is enough for `any`.
        assert!(condition_met(WakeupMode::Any, &targets, &unanswered));
    }
}

// =============================================================================
// The check-in time
// =============================================================================

#[test]
fn the_check_in_defaults_to_four_hours_and_is_held_to_its_range() {
    assert_eq!(DEFAULT_CHECK_IN_MINUTES, 240);
    assert_eq!(MIN_CHECK_IN_MINUTES, 30);
    assert_eq!(MAX_CHECK_IN_MINUTES, 1440);

    let now = 1_000_000;
    assert_eq!(check_in_at(now, None), now + 240 * MINUTE);
    assert_eq!(check_in_at(now, Some(90)), now + 90 * MINUTE);
    assert_eq!(check_in_at(now, Some(30)), now + 30 * MINUTE);
    assert_eq!(check_in_at(now, Some(1440)), now + 1440 * MINUTE);
    // Too soon and too late are brought into range, not refused.
    assert_eq!(check_in_at(now, Some(0)), now + 30 * MINUTE);
    assert_eq!(check_in_at(now, Some(29)), now + 30 * MINUTE);
    assert_eq!(check_in_at(now, Some(u32::MAX)), now + 1440 * MINUTE);
}

// =============================================================================
// The waiting session
// =============================================================================

#[test]
fn the_waiting_session_is_idle_busy_or_stopped() {
    use CompletionReason::*;
    use SessionStatus::*;
    use WaitingSession::{Busy, Idle, Stopped};
    let cases = [
        (Completed, Some(TurnComplete), Idle),
        (Completed, Some(HeldUntilCap), Idle),
        (Completed, None, Idle),
        // A Stop during the turn's wait on background work, and also the
        // agent process exiting under that wait: the row cannot say which,
        // so it is not what removes a wake-up (`drop_reason`).
        (Completed, Some(HoldStopped), Idle),
        (Queued, None, Busy),
        (Running, None, Busy),
        (Disconnected, None, Busy),
        // Auto-resumes when the limit resets.
        (Paused, Some(RateLimited), Busy),
        (Cancelled, Some(Interrupted), Stopped),
        (Cancelled, Some(ProjectSessionInterrupted), Stopped),
        (Cancelled, None, Stopped),
        // A quit is not the user stopping the session.
        (Cancelled, Some(AppQuit), Busy),
        (Error, Some(AppQuit), Busy),
        (Error, Some(Detached), Busy),
        (Error, Some(Crashed), Stopped),
        (Error, Some(RemoteAgentLost), Stopped),
        (Error, None, Stopped),
    ];
    for (status, reason, expected) in cases {
        let session = row(status.clone(), reason.clone());
        assert_eq!(
            waiting_session_state(&session),
            expected,
            "{status:?} / {reason:?}"
        );
    }
}

// =============================================================================
// The decision
// =============================================================================

#[test]
fn a_wakeup_fires_when_its_condition_holds_and_its_session_is_idle() {
    let gate = answered();
    let met = snapshot(WakeupMode::All, vec![completed(), completed()]);
    assert_eq!(
        decide(&met, &gate, 2_000),
        Decision::Fire(WakeReason::TargetsEnded)
    );

    let unmet = snapshot(WakeupMode::All, vec![completed(), running()]);
    assert_eq!(decide(&unmet, &gate, 2_000), Decision::Wait);

    let any = snapshot(WakeupMode::Any, vec![completed(), running()]);
    assert_eq!(
        decide(&any, &gate, 2_000),
        Decision::Fire(WakeReason::TargetsEnded)
    );
}

#[test]
fn a_wakeup_checks_in_once_its_deadline_passes() {
    let gate = answered();
    let waiting = snapshot(WakeupMode::All, vec![running()]);
    assert_eq!(decide(&waiting, &gate, 9_999), Decision::Wait);
    assert_eq!(
        decide(&waiting, &gate, 10_000),
        Decision::Fire(WakeReason::CheckIn)
    );

    // With the condition met as well, the wake-up says so: the news is that
    // the sessions ended, not that time passed.
    let met = snapshot(WakeupMode::All, vec![completed()]);
    assert_eq!(
        decide(&met, &gate, 20_000),
        Decision::Fire(WakeReason::TargetsEnded)
    );

    let mut no_check_in = snapshot(WakeupMode::All, vec![running()]);
    no_check_in.wakeup.check_in_at = None;
    assert_eq!(decide(&no_check_in, &gate, i64::MAX), Decision::Wait);
}

#[test]
fn a_wakeup_waits_while_its_session_is_busy() {
    let gate = answered();
    // Due on both counts, so only the session's own state holds it back.
    let due = || snapshot(WakeupMode::All, vec![completed()]);
    let now = 20_000;

    for (status, reason) in [
        (SessionStatus::Running, None),
        (SessionStatus::Queued, None),
        (SessionStatus::Disconnected, None),
        (SessionStatus::Paused, Some(CompletionReason::RateLimited)),
        (SessionStatus::Cancelled, Some(CompletionReason::AppQuit)),
        (SessionStatus::Error, Some(CompletionReason::Detached)),
    ] {
        let mut snapshot = due();
        snapshot.session = Some(row(status.clone(), reason));
        assert_eq!(decide(&snapshot, &gate, now), Decision::Wait, "{status:?}");
    }
}

/// The user's queued message goes first, but only until the check-in time.
/// A follow-up can stay queued with nothing left to send it (a failed drain,
/// a late Stop), and a wake-up that waited behind it without limit would
/// never be delivered.
#[test]
fn a_queued_message_holds_a_wakeup_back_until_its_check_in_and_no_longer() {
    let gate = answered();

    let mut met = snapshot(WakeupMode::All, vec![completed()]);
    met.has_queued_message = true;
    assert_eq!(decide(&met, &gate, 2_000), Decision::Wait);
    assert_eq!(decide(&met, &gate, 9_999), Decision::Wait);
    // Delivered for what it is: the sessions ended. Not a check-in.
    assert_eq!(
        decide(&met, &gate, 10_000),
        Decision::Fire(WakeReason::TargetsEnded)
    );

    // The check-in itself does not wait for the queue either.
    let mut unmet = snapshot(WakeupMode::All, vec![running()]);
    unmet.has_queued_message = true;
    assert_eq!(decide(&unmet, &gate, 9_999), Decision::Wait);
    assert_eq!(
        decide(&unmet, &gate, 10_000),
        Decision::Fire(WakeReason::CheckIn)
    );
}

/// A follow-up that is being sent holds the wake-up whatever the time: its
/// resume is about to claim the session, and a wake-up delivered then would
/// race it for the row and could send the user's message a turn late with
/// an error on it. Before this a claimed message was a queued one, and from
/// the check-in time on the wake-up fired beside the send.
///
/// Only a recent claim is a send in flight. One left behind by a send that
/// never finished is released at the next launch and by nothing sooner, so
/// it holds like a queued message: until the check-in.
#[test]
fn a_message_being_sent_holds_a_wakeup_past_its_check_in_while_the_claim_is_fresh() {
    let gate = answered();
    let check_in = 10_000;
    let sending = |claimed_at: i64, targets: Vec<Option<Session>>| {
        let mut snapshot = snapshot(WakeupMode::All, targets);
        snapshot.has_queued_message = true;
        snapshot.message_claimed_at = Some(claimed_at);
        snapshot
    };

    // Claimed a moment ago, check-in overdue: neither kind of delivery
    // overtakes the send.
    let now = check_in + 5_000;
    let met = sending(now - 1_000, vec![completed()]);
    assert_eq!(decide(&met, &gate, now), Decision::Wait);
    let unmet = sending(now - 1_000, vec![running()]);
    assert_eq!(decide(&unmet, &gate, now), Decision::Wait);
    // Up to the bound and not at it.
    let claimed_at = now - SEND_IN_FLIGHT_MS;
    assert_eq!(
        decide(&sending(claimed_at + 1, vec![completed()]), &gate, now),
        Decision::Wait
    );

    // A claim that old is a message nobody is sending. It is past the
    // check-in, so the wake-up goes.
    assert_eq!(
        decide(&sending(claimed_at, vec![completed()]), &gate, now),
        Decision::Fire(WakeReason::TargetsEnded)
    );
    assert_eq!(
        decide(&sending(claimed_at, vec![running()]), &gate, now),
        Decision::Fire(WakeReason::CheckIn)
    );
    // Before the check-in it still goes first, as any unsent message does.
    let stale = sending(1_000 - SEND_IN_FLIGHT_MS, vec![completed()]);
    assert_eq!(decide(&stale, &gate, check_in - 1), Decision::Wait);
}

/// An overdue check-in does not start a turn while the launch offer that
/// covers one of its sessions is still open: the user has not said whether
/// that session runs again, and the turn could only guess.
#[test]
fn a_check_in_is_held_while_the_launch_offer_is_open() {
    let now = 20_000;
    let waiting = || {
        snapshot(
            WakeupMode::All,
            vec![
                Some(quit_ended_row(SessionStatus::Cancelled, 500)),
                completed(),
            ],
        )
    };

    // The offer is open and unanswered: the marker is behind the row.
    let offered = AnswerGate::new(499, []).with_offer_pending(true);
    assert_eq!(decide(&waiting(), &offered, now), Decision::Wait);

    // Answered, and the session is one the answer is restarting.
    let mut snapshot = waiting();
    let restarted = snapshot.targets[0].as_ref().unwrap().id.clone();
    let restarting = AnswerGate::new(500, [restarted]);
    assert_eq!(decide(&snapshot, &restarting, now), Decision::Wait);

    // Answered with nothing restarted: the row is the end of that session,
    // so the condition holds and the wake-up says so.
    let declined = AnswerGate::new(500, []);
    assert_eq!(
        decide(&snapshot, &declined, now),
        Decision::Fire(WakeReason::TargetsEnded)
    );

    // Restarted and running again, with the offer closed: an ordinary
    // overdue check-in.
    snapshot.targets[0] = running();
    assert_eq!(
        decide(&snapshot, &declined, now),
        Decision::Fire(WakeReason::CheckIn)
    );
}

/// The hold has an end. The offer can only be answered at the desktop, and a
/// restart run that stalls never says it is over, so an offer nobody answers
/// used to hold the check-in for good, and with it a wake-up whose condition
/// waits on the same answer. From the gate's bound on, the check-in goes out
/// and reports the sessions as the quit left them.
#[test]
fn a_launch_offer_holds_a_check_in_only_until_its_bound() {
    let held_until = 50_000;
    let waiting = snapshot(
        WakeupMode::All,
        vec![
            Some(quit_ended_row(SessionStatus::Cancelled, 500)),
            completed(),
        ],
    );
    let restarted = waiting.targets[0].as_ref().unwrap().id.clone();
    let offered = AnswerGate::new(499, [])
        .with_offer_pending(true)
        .holding_check_ins_until(held_until);
    let stalled = AnswerGate::new(500, [restarted]).holding_check_ins_until(held_until);

    for gate in [&offered, &stalled] {
        // The check-in (at 10 000) is long overdue and held.
        assert_eq!(decide(&waiting, gate, held_until - 1), Decision::Wait);
        assert_eq!(
            decide(&waiting, gate, held_until),
            Decision::Fire(WakeReason::CheckIn)
        );
        // The bound releases the check-in, not the condition: the session
        // still awaits its answer.
        assert!(!condition_met(WakeupMode::All, &waiting.targets, gate));
    }
}

/// A quit-ended row newer than the marker with no offer open in this process
/// (the dead-owner sweep, or another Staged process's quit, ended it after
/// this launch looked) has no answer coming before the next launch. The
/// check-in is the only thing that releases a wake-up waiting on it, so it
/// is not held.
#[test]
fn a_check_in_is_not_held_for_a_row_no_open_offer_covers() {
    let waiting = snapshot(
        WakeupMode::All,
        vec![Some(quit_ended_row(SessionStatus::Error, 500))],
    );
    let no_offer = AnswerGate::new(499, []);
    // The condition still waits for the next launch's answer.
    assert_eq!(decide(&waiting, &no_offer, 9_999), Decision::Wait);
    assert_eq!(
        decide(&waiting, &no_offer, 10_000),
        Decision::Fire(WakeReason::CheckIn)
    );

    // An open offer holds only sessions that await an answer: one that is
    // simply still running checks in as usual.
    let running_target = snapshot(WakeupMode::All, vec![running()]);
    let offered = AnswerGate::new(499, []).with_offer_pending(true);
    assert_eq!(
        decide(&running_target, &offered, 10_000),
        Decision::Fire(WakeReason::CheckIn)
    );
}

#[test]
fn a_wakeup_is_dropped_with_a_session_that_was_stopped_failed_or_deleted() {
    let gate = answered();
    let due = || snapshot(WakeupMode::All, vec![completed()]);
    let dropped =
        |snapshot: &WakeupSnapshot| matches!(decide(snapshot, &gate, 20_000), Decision::Drop(_));

    for (status, reason) in [
        (
            SessionStatus::Cancelled,
            Some(CompletionReason::Interrupted),
        ),
        (SessionStatus::Error, Some(CompletionReason::Crashed)),
    ] {
        let mut snapshot = due();
        snapshot.session = Some(row(status.clone(), reason));
        assert!(dropped(&snapshot), "{status:?}");
    }

    // Not yet due makes no difference: the wake-up goes when the session
    // stops, not when its targets end.
    let mut stopped_early = snapshot(WakeupMode::All, vec![running()]);
    stopped_early.session = Some(row(
        SessionStatus::Cancelled,
        Some(CompletionReason::Interrupted),
    ));
    assert!(matches!(
        decide(&stopped_early, &gate, 2_000),
        Decision::Drop(_)
    ));

    let mut deleted = due();
    deleted.session = None;
    assert!(dropped(&deleted));

    // A row whose targets could not be read (see `store::session_wakeups`).
    let nothing_to_wait_on = snapshot(WakeupMode::All, vec![]);
    assert!(dropped(&nothing_to_wait_on));
}

/// `completed`/`hold_stopped` is what a Stop during a turn's wait on
/// background work records, and also what the agent process exiting under
/// that wait records, which is a healthy end. The row alone must not remove
/// the wake-up, or a session whose agent exited would look finished with
/// nothing waiting.
#[test]
fn a_hold_stopped_row_alone_does_not_remove_the_wakeup() {
    let gate = answered();
    let mut held = snapshot(WakeupMode::All, vec![running()]);
    held.session = Some(row(
        SessionStatus::Completed,
        Some(CompletionReason::HoldStopped),
    ));
    assert_eq!(drop_reason(&held, false), None);
    assert_eq!(decide(&held, &gate, 2_000), Decision::Wait);

    held.targets = vec![completed()];
    assert_eq!(
        decide(&held, &gate, 2_000),
        Decision::Fire(WakeReason::TargetsEnded)
    );
}

/// What the row cannot say, the runner does: a Stop the user asked for
/// removes the wake-up whatever the run was recorded as. A Stop that lands
/// while a finished turn is being recorded leaves `completed`/`turn_complete`,
/// which reads like any finished turn.
#[test]
fn a_requested_stop_removes_the_wakeup_whatever_the_row_reads() {
    for reason in [
        CompletionReason::TurnComplete,
        CompletionReason::HeldUntilCap,
        CompletionReason::HoldStopped,
    ] {
        let mut stopped = snapshot(WakeupMode::All, vec![running()]);
        stopped.session = Some(row(SessionStatus::Completed, Some(reason.clone())));
        assert_eq!(drop_reason(&stopped, false), None, "{reason:?}");
        assert_eq!(
            drop_reason(&stopped, true),
            Some("its session was stopped"),
            "{reason:?}"
        );
    }

    // The rows that say so themselves do not need the runner's word.
    let mut cancelled = snapshot(WakeupMode::All, vec![running()]);
    cancelled.session = Some(row(
        SessionStatus::Cancelled,
        Some(CompletionReason::Interrupted),
    ));
    assert!(drop_reason(&cancelled, false).is_some());
    // A quit is not a stop, and is never reported as one (`run_ended`).
    let mut quit = snapshot(WakeupMode::All, vec![running()]);
    quit.session = Some(row(
        SessionStatus::Cancelled,
        Some(CompletionReason::AppQuit),
    ));
    assert_eq!(drop_reason(&quit, false), None);
}
