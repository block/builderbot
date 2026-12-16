//! A pass over the armed wake-ups: who is woken, with what, and what
//! becomes of the row.

use std::sync::atomic::{AtomicBool, Ordering};

use super::super::arm::{arm, ArmOutcome};
use super::super::deliver::{deliver, Delivery};
use super::super::message::WAKE_UP_TAG;
use super::super::pass::{run_pass, PassEnv, PassReport};
use super::{end, fixture, Fixture, Resumes, GUIDANCE};
use crate::launch_resume::AnswerGate;
use crate::project_mcp::wakeup_target::handle_for_target;
use crate::session_commands::ClaimedResume;
use crate::store::{
    self, CompletionReason, MessageRole, Session, SessionStatus, WakeupArtifactKind, WakeupMode,
};

fn delivered_to(f: &Fixture) -> PassReport {
    PassReport {
        delivered: vec![f.parent.id.clone()],
        ..PassReport::default()
    }
}

fn dropped_for(f: &Fixture) -> PassReport {
    PassReport {
        dropped: vec![f.parent.id.clone()],
        ..PassReport::default()
    }
}

/// Put the parent back to work and end that turn with `status`/`reason`.
pub(super) fn run_parent_turn(f: &Fixture, status: SessionStatus, reason: CompletionReason) {
    assert!(f.store.transition_to_running(&f.parent.id).unwrap());
    end(&f.store, &f.parent.id, status, reason);
}

// =============================================================================
// Firing
// =============================================================================

#[tokio::test]
async fn an_idle_session_is_resumed_once_with_the_wake_up_message() {
    let f = fixture();
    let (first, first_target) = f.note_child();
    let (second, second_target) = f.child(WakeupArtifactKind::Commit);
    f.arm(WakeupMode::All, &[&first_target, &second_target]);
    let resumes = Resumes::default();

    // One down, one to go.
    f.complete(&first.id);
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert!(resumes.sessions().is_empty());
    assert!(f.armed().is_some());

    end(
        &f.store,
        &second.id,
        SessionStatus::Error,
        CompletionReason::Crashed,
    );
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));

    // The resume was claimed for real: the session is running its new turn,
    // and the wake-up is spent.
    assert_eq!(resumes.sessions(), vec![f.parent.id.clone()]);
    assert_eq!(f.status(&f.parent.id), SessionStatus::Running);
    assert_eq!(f.armed(), None);

    let message = &resumes.messages()[0];
    assert!(message.starts_with(&format!("<{WAKE_UP_TAG}>")));
    assert!(message.contains("every repo session you asked to be woken for has ended"));
    for (target, state) in [(&first_target, "completed"), (&second_target, "failed")] {
        let handle = handle_for_target(target).unwrap();
        assert!(
            message.contains(&format!("- `{handle}` (")) && message.contains(state),
            "{message}"
        );
    }
    assert!(message.contains(GUIDANCE));

    // Nothing is left to deliver, during the woken turn or after it.
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    f.complete(&f.parent.id);
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert_eq!(resumes.sessions().len(), 1);
}

#[tokio::test]
async fn any_fires_on_the_first_ending_and_reports_the_rest_as_they_are() {
    let f = fixture();
    let (first, first_target) = f.note_child();
    let (_second, second_target) = f.note_child();
    f.arm(WakeupMode::Any, &[&first_target, &second_target]);
    let resumes = Resumes::default();

    assert_eq!(f.pass(&resumes).await, PassReport::default());
    f.complete(&first.id);
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));

    let message = &resumes.messages()[0];
    assert!(message.contains("at least one of the repo sessions"));
    assert!(message.contains("): completed"));
    assert!(message.contains("): running, last activity"));
    assert!(message.contains("call `wake_when_repo_sessions_end` again with their handles"));
    // One-shot: the second ending wakes nobody unless the session arms again.
    assert_eq!(f.armed(), None);
}

#[tokio::test]
async fn a_deleted_target_counts_as_ended_and_is_reported_as_deleted() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    let resumes = Resumes::default();

    f.store.delete_session(&child.id).unwrap();
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
    assert!(resumes.messages()[0].contains("(note): deleted"));
}

#[tokio::test]
async fn a_check_in_wakes_the_session_with_the_targets_as_they_are() {
    let f = fixture();
    let (_child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let check_in_at = wakeup.check_in_at.expect("a default check-in");
    let resumes = Resumes::default();

    let report = f
        .pass_with(&resumes, check_in_at - 1, AnswerGate::all_answered())
        .await;
    assert_eq!(report, PassReport::default());

    let report = f
        .pass_with(&resumes, check_in_at, AnswerGate::all_answered())
        .await;
    assert_eq!(report, delivered_to(&f));
    let message = &resumes.messages()[0];
    assert!(message.contains("to check in"));
    assert!(message.contains("): running, last activity"));
    // A check-in spends the wake-up like any delivery; the agent arms again
    // if it wants to keep waiting.
    assert_eq!(f.armed(), None);
}

/// For a while after launch a check-in is not delivered even when it is
/// long overdue: the launch offer has not been built yet and sessions the
/// last run left `disconnected` are still being settled, so the turn would
/// report states that are about to change. The condition is not held: what
/// has ended has ended.
#[tokio::test]
async fn a_check_in_overdue_at_launch_waits_out_the_grace() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let check_in_at = wakeup.check_in_at.expect("a default check-in");
    let resumes = Resumes::default();
    // Relaunched the next morning, with the check-in hours overdue.
    let launched = check_in_at + 8 * 3_600_000;
    let check_ins_from = launched + 120_000;
    let gate = AnswerGate::all_answered;

    for now in [launched, check_ins_from - 1] {
        let report = f.pass_launched(&resumes, now, check_ins_from, gate()).await;
        assert_eq!(report, PassReport::default());
        assert!(resumes.sessions().is_empty());
        assert!(f.armed().is_some());
    }

    let report = f
        .pass_launched(&resumes, check_ins_from, check_ins_from, gate())
        .await;
    assert_eq!(report, delivered_to(&f));
    assert!(resumes.messages()[0].contains("to check in"));

    // A condition that holds is delivered inside the grace.
    f.complete(&f.parent.id);
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let report = f
        .pass_launched(&resumes, launched, check_ins_from, gate())
        .await;
    assert_eq!(report, delivered_to(&f));
    assert!(resumes.messages()[1].contains("has ended"));
}

#[tokio::test]
async fn wake_ups_for_several_sessions_are_each_decided_on_their_own() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);

    // A second project session, waiting on a session of its own that is
    // still running.
    let other = Session::new_running("Another project", std::path::Path::new("/tmp"))
        .with_agent("acp-other");
    f.store.create_session(&other).unwrap();
    f.complete(&other.id);
    let (_other_child, other_target) = f.child_of(&other.id, WakeupArtifactKind::Note);
    let armed = arm(
        &f.store,
        &AnswerGate::all_answered(),
        super::WakeupRequest {
            session_id: other.id.clone(),
            mode: WakeupMode::All,
            targets: vec![other_target],
            check_in_after_minutes: None,
        },
        store::now_timestamp(),
    )
    .unwrap();
    assert!(matches!(armed, ArmOutcome::Armed { .. }));

    let resumes = Resumes::default();
    f.complete(&child.id);
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
    assert_eq!(resumes.sessions(), vec![f.parent.id.clone()]);
    assert!(f.store.get_session_wakeup(&other.id).unwrap().is_some());
}

// =============================================================================
// Waiting
// =============================================================================

#[tokio::test]
async fn a_wake_up_never_lands_in_a_running_turn() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    let resumes = Resumes::default();

    // The user sent the session a message: it is mid-turn when the child
    // ends, and the wake-up stays armed across that turn.
    assert!(f.store.transition_to_running(&f.parent.id).unwrap());
    f.complete(&child.id);
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert!(f.armed().is_some());

    f.complete(&f.parent.id);
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
}

#[tokio::test]
async fn a_queued_message_from_the_user_goes_first() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    let resumes = Resumes::default();

    // The user's turn ends with a follow-up of theirs still queued behind
    // it; the queue's drain will resume the session on that message.
    assert!(f.store.transition_to_running(&f.parent.id).unwrap());
    let queued = f
        .store
        .add_queued_session_message(&f.parent.id, "one more thing", &[], None)
        .unwrap();
    f.complete(&child.id);
    f.complete(&f.parent.id);
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert!(f.armed().is_some());

    // The drain sends it; that turn runs and ends; then the wake-up fires.
    assert!(f
        .store
        .claim_queued_session_message(&queued.id)
        .unwrap()
        .is_some());
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    let message_id = f
        .store
        .add_session_message(&f.parent.id, MessageRole::User, "one more thing")
        .unwrap();
    assert!(f
        .store
        .mark_queued_session_message_sent(&queued.id, message_id)
        .unwrap());
    run_parent_turn(&f, SessionStatus::Completed, CompletionReason::TurnComplete);
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
    assert_eq!(resumes.sessions().len(), 1);
}

/// A follow-up can be left queued with nothing to send it: its drain failed
/// and released it, or a late Stop skipped the drain, and a project session
/// has no branch queue to kick it later. The wake-up waits behind it until
/// its check-in time and is delivered then, as what it is.
#[tokio::test]
async fn a_message_stuck_in_the_queue_does_not_hold_a_wake_up_past_its_check_in() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let check_in_at = wakeup.check_in_at.expect("a default check-in");
    let resumes = Resumes::default();
    // Queued during a turn of the user's that then ended without the drain
    // sending it.
    assert!(f.store.transition_to_running(&f.parent.id).unwrap());
    f.store
        .add_queued_session_message(&f.parent.id, "one more thing", &[], None)
        .unwrap();
    f.complete(&f.parent.id);
    f.complete(&child.id);

    let report = f
        .pass_with(&resumes, check_in_at - 1, AnswerGate::all_answered())
        .await;
    assert_eq!(report, PassReport::default());
    assert!(f.armed().is_some());

    let report = f
        .pass_with(&resumes, check_in_at, AnswerGate::all_answered())
        .await;
    assert_eq!(report, delivered_to(&f));
    let message = &resumes.messages()[0];
    assert!(message.contains("every repo session you asked to be woken for has ended"));
    assert!(!message.contains("to check in"));
}

/// Past the check-in a queued message no longer holds the wake-up, but one
/// that is being sent does: the drain has claimed it and its resume is
/// about to claim the session. A wake-up delivered in that moment used to
/// race the resume for the row, and when it won, the user's message failed
/// with "already running" and went a turn late. The pass leaves the session
/// to the send, and delivers once the send has settled.
#[tokio::test]
async fn an_overdue_wake_up_does_not_overtake_a_message_that_is_being_sent() {
    let f = fixture();
    let (child, target) = f.note_child();
    // Armed five hours ago: the check-in fell due an hour ago.
    let wakeup = f.arm_at(
        WakeupMode::All,
        &[&target],
        store::now_timestamp() - 5 * 3_600_000,
    );
    assert!(wakeup.check_in_at.unwrap() < store::now_timestamp());
    let resumes = Resumes::default();
    assert!(f.store.transition_to_running(&f.parent.id).unwrap());
    let queued = f
        .store
        .add_queued_session_message(&f.parent.id, "one more thing", &[], None)
        .unwrap();
    f.complete(&f.parent.id);
    f.complete(&child.id);

    // The drain claims the message; its resume has not claimed the row yet.
    assert!(f
        .store
        .claim_queued_session_message(&queued.id)
        .unwrap()
        .is_some());
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.status(&f.parent.id), SessionStatus::Completed);
    assert!(f.armed().is_some());

    // The send fails and the message goes back to the queue, where nothing
    // will send it: it holds the overdue wake-up no longer.
    assert!(f
        .store
        .release_queued_session_message(&queued.id, Some("could not start"))
        .unwrap());
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
}

/// The row reads `completed` a moment before the runner lets go of the
/// session. A pass in that window does not claim it; it asks to be run
/// again.
#[tokio::test]
async fn a_session_the_runner_still_holds_is_tried_again_shortly() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let resumes = Resumes::default();

    let hold = f.registry.hold(&f.parent.id);
    assert_eq!(
        f.pass(&resumes).await,
        PassReport {
            retry_soon: true,
            ..PassReport::default()
        }
    );
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.status(&f.parent.id), SessionStatus::Completed);
    assert!(f.armed().is_some());

    drop(hold);
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
}

#[tokio::test]
async fn nothing_is_delivered_while_the_app_is_quitting() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let resumes = Resumes::default();

    let quitting = AtomicBool::new(true);
    let pass = || {
        run_pass(
            &f.store,
            &f.registry,
            PassEnv {
                now: store::now_timestamp(),
                check_ins_from: 0,
                gate: AnswerGate::all_answered,
                note_guidance: |_: &Session| GUIDANCE.to_string(),
                quitting: || quitting.load(Ordering::SeqCst),
                left_armed: |_| {},
            },
            resumes.recorder(),
        )
    };
    assert_eq!(pass().await, PassReport::default());
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.status(&f.parent.id), SessionStatus::Completed);
    // Still armed for the next launch.
    assert!(f.armed().is_some());

    quitting.store(false, Ordering::SeqCst);
    assert_eq!(pass().await, delivered_to(&f));
}

/// A quit that begins after the pass has started still stops the delivery:
/// the flag is read again when a wake-up is about to fire.
#[tokio::test]
async fn a_quit_that_begins_mid_pass_stops_the_delivery() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let resumes = Resumes::default();

    let asked = AtomicBool::new(false);
    let report = run_pass(
        &f.store,
        &f.registry,
        PassEnv {
            now: store::now_timestamp(),
            check_ins_from: 0,
            gate: AnswerGate::all_answered,
            note_guidance: |_: &Session| GUIDANCE.to_string(),
            // Not quitting when the pass starts; quitting from then on.
            quitting: || asked.swap(true, Ordering::SeqCst),
            left_armed: |_| {},
        },
        resumes.recorder(),
    )
    .await;
    assert_eq!(report, PassReport::default());
    assert!(resumes.sessions().is_empty());
    assert!(f.armed().is_some());
}

/// A session the quit ended keeps its wake-up: the quit was not a Stop, and
/// the wake-up fires after the session's next turn, however that starts.
#[tokio::test]
async fn a_session_the_quit_ended_keeps_its_wake_up() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let resumes = Resumes::default();

    run_parent_turn(&f, SessionStatus::Cancelled, CompletionReason::AppQuit);
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert!(f.armed().is_some());

    // Launch resume, or the user, runs it again; when that turn ends the
    // wake-up is delivered.
    run_parent_turn(&f, SessionStatus::Completed, CompletionReason::TurnComplete);
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
}

// =============================================================================
// Dropping
// =============================================================================

#[tokio::test]
async fn stopping_the_session_removes_its_wake_up() {
    for (status, reason) in [
        (SessionStatus::Cancelled, CompletionReason::Interrupted),
        (SessionStatus::Error, CompletionReason::Crashed),
    ] {
        let f = fixture();
        let (child, target) = f.note_child();
        f.arm(WakeupMode::All, &[&target]);
        let resumes = Resumes::default();

        // The user sends a message, then stops that turn (or it fails).
        run_parent_turn(&f, status.clone(), reason);
        assert_eq!(f.pass(&resumes).await, dropped_for(&f), "{status:?}");
        assert_eq!(f.armed(), None);

        // The child ending afterwards wakes nobody.
        f.complete(&child.id);
        assert_eq!(f.pass(&resumes).await, PassReport::default());
        assert!(resumes.sessions().is_empty());
        assert_eq!(f.status(&f.parent.id), status);
    }
}

/// `completed`/`hold_stopped` is also how a turn ends when the agent process
/// exits under its wait on background work, which nobody asked for and the
/// runner treats as a healthy end. A pass keeps the wake-up for that row and
/// delivers it; a Stop is the runner's to report (`run_ended`).
#[tokio::test]
async fn an_agent_that_exited_under_its_hold_keeps_its_wake_up() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    let resumes = Resumes::default();

    run_parent_turn(&f, SessionStatus::Completed, CompletionReason::HoldStopped);
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert!(f.armed().is_some());

    f.complete(&child.id);
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
    assert_eq!(resumes.sessions(), vec![f.parent.id.clone()]);
}

#[tokio::test]
async fn a_session_that_cannot_be_resumed_loses_its_wake_up() {
    let f = fixture();
    // No agent conversation to load: nothing a later attempt could resume.
    let unresumable = Session::new_running("No conversation", std::path::Path::new("/tmp"));
    f.store.create_session(&unresumable).unwrap();
    let (child, target) = f.child_of(&unresumable.id, WakeupArtifactKind::Note);
    arm(
        &f.store,
        &AnswerGate::all_answered(),
        super::WakeupRequest {
            session_id: unresumable.id.clone(),
            mode: WakeupMode::All,
            targets: vec![target],
            check_in_after_minutes: None,
        },
        store::now_timestamp(),
    )
    .unwrap();
    // It ends its turn to wait, which is not a finish.
    f.complete(&unresumable.id);
    assert_eq!(f.finished_at(&unresumable.id), None);
    f.complete(&child.id);
    let resumes = Resumes::default();

    let before = store::now_timestamp();
    let report = f.pass(&resumes).await;
    assert_eq!(report.dropped, vec![unresumable.id.clone()]);
    assert!(report.delivered.is_empty());
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.store.get_session_wakeup(&unresumable.id).unwrap(), None);
    assert_eq!(f.status(&unresumable.id), SessionStatus::Completed);
    // Nothing will wake it, so that turn was its last: it finished when the
    // wake-up was given up on.
    let finished_at = f.finished_at(&unresumable.id).expect("finished");
    assert!(finished_at >= before);
}

/// A wake-up whose targets this build cannot read names nothing to wait on,
/// and is dropped. Its session ended its turn to wait and will not be woken:
/// that turn was its last, and the drop records it as finished.
#[tokio::test]
async fn a_wake_up_that_names_nothing_is_dropped_and_its_session_has_finished() {
    let f = fixture();
    let (_child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    f.set_finished_at(&f.parent.id, None);
    f.store
        .hold_connection()
        .execute(
            "UPDATE session_wakeups SET targets = 'not a list' WHERE session_id = ?1",
            rusqlite::params![f.parent.id],
        )
        .unwrap();
    let resumes = Resumes::default();

    let before = store::now_timestamp();
    assert_eq!(f.pass(&resumes).await, dropped_for(&f));

    assert_eq!(f.armed(), None);
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.status(&f.parent.id), SessionStatus::Completed);
    let finished_at = f.finished_at(&f.parent.id).expect("finished");
    assert!(finished_at >= before);
}

/// One row this build cannot decode is one session that is not woken. It
/// used to fail the list a pass works from, so every pass ended there and
/// nobody was woken for as long as the row was in the table.
#[tokio::test]
async fn a_wake_up_row_that_cannot_be_decoded_does_not_stop_the_others_being_delivered() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    // Another project session's wake-up, armed earlier, with text where
    // its check-in time belongs.
    let other = Session::new_running("Another project", std::path::Path::new("/tmp"))
        .with_agent("acp-other");
    f.store.create_session(&other).unwrap();
    f.complete(&other.id);
    let (_other_child, other_target) = f.child_of(&other.id, WakeupArtifactKind::Note);
    let armed = arm(
        &f.store,
        &AnswerGate::all_answered(),
        super::WakeupRequest {
            session_id: other.id.clone(),
            mode: WakeupMode::All,
            targets: vec![other_target],
            check_in_after_minutes: None,
        },
        store::now_timestamp() - 60_000,
    );
    assert!(matches!(armed, Ok(ArmOutcome::Armed { .. })));
    f.store
        .hold_connection()
        .execute(
            "UPDATE session_wakeups SET check_in_at = 'tomorrow' WHERE session_id = ?1",
            rusqlite::params![other.id],
        )
        .unwrap();
    assert!(f.store.get_session_wakeup(&other.id).is_err());
    let resumes = Resumes::default();

    f.complete(&child.id);
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
    assert_eq!(resumes.sessions(), vec![f.parent.id.clone()]);
    assert_eq!(f.status(&other.id), SessionStatus::Completed);
}

// =============================================================================
// Between the decision and the claim
// =============================================================================

/// A pass finds a wake-up due, then reads what its targets came to, then
/// claims the session, and waits on the blocking pool before each. A
/// message of the user's that turns up for the session in that time is to
/// go first, as one that was there before the pass is: the claim asks for
/// the decision again, finds the message, and leaves the session to it.
/// The claim used to check only that the session was still idle with the
/// wake-up armed, so the wake-up took the row, and the message's own resume
/// was refused and went a turn late.
#[tokio::test]
async fn a_message_that_turns_up_between_the_decision_and_the_claim_goes_before_the_wake_up() {
    /// How the message turns up.
    #[derive(Clone, Copy, Debug)]
    enum Gap {
        /// A follow-up was left queued with nothing to send it, and the
        /// wake-up is overdue, so it no longer waits behind it. The user
        /// presses Send now: the message is claimed for sending, and its
        /// resume is about to claim the session.
        SentNow,
        /// A reply to the session is held for it while its branch's project
        /// is being transferred: queued, whatever the session's status.
        HeldReply,
    }
    for gap in [Gap::SentNow, Gap::HeldReply] {
        let f = fixture();
        let (child, target) = f.note_child();
        let resumes = Resumes::default();
        let stuck = match gap {
            Gap::SentNow => {
                // Armed five hours ago: the check-in fell due an hour ago.
                let wakeup = f.arm_at(
                    WakeupMode::All,
                    &[&target],
                    store::now_timestamp() - 5 * 3_600_000,
                );
                assert!(wakeup.check_in_at.unwrap() < store::now_timestamp());
                assert!(f.store.transition_to_running(&f.parent.id).unwrap());
                let queued = f
                    .store
                    .add_queued_session_message(&f.parent.id, "one more thing", &[], None)
                    .unwrap();
                f.complete(&f.parent.id);
                Some(queued)
            }
            Gap::HeldReply => {
                f.arm(WakeupMode::All, &[&target]);
                None
            }
        };
        f.complete(&child.id);

        let turned_up = std::cell::RefCell::new(None);
        let report = f
            .pass_with_gap(&resumes, store::now_timestamp(), || {
                let message = match &stuck {
                    Some(queued) => f
                        .store
                        .claim_queued_session_message(&queued.id)
                        .unwrap()
                        .expect("Send now claims the message"),
                    None => f
                        .store
                        .add_queued_session_message_held_for_transfer(
                            &f.parent.id,
                            "one more thing",
                            &[],
                            None,
                        )
                        .unwrap(),
                };
                assert!(
                    turned_up.replace(Some(message)).is_none(),
                    "one wake-up was due"
                );
            })
            .await;
        let message = turned_up
            .into_inner()
            .unwrap_or_else(|| panic!("{gap:?}: the wake-up was found due"));

        // Nobody was woken, and the session is the message's to claim.
        assert_eq!(report, PassReport::default(), "{gap:?}");
        assert!(resumes.sessions().is_empty(), "{gap:?}");
        assert_eq!(f.status(&f.parent.id), SessionStatus::Completed, "{gap:?}");
        assert!(!f.registry.is_live(&f.parent.id), "{gap:?}");
        assert!(f.armed().is_some(), "{gap:?}");

        // The message's resume claims the row, as it does for any stopped
        // session. A wake-up that had got there first refused it.
        if stuck.is_none() {
            assert!(f
                .store
                .claim_queued_session_message(&message.id)
                .unwrap()
                .is_some());
        }
        let session = f.store.get_session(&f.parent.id).unwrap().unwrap();
        let claim = crate::session_commands::continue_resume_gate(&f.store, &f.registry, session)
            .unwrap()
            .unwrap_or_else(|refused| panic!("{gap:?}: the message's resume: {refused:?}"));
        let message_id = f
            .store
            .add_session_message(&f.parent.id, MessageRole::User, "one more thing")
            .unwrap();
        assert!(f
            .store
            .mark_queued_session_message_sent(&message.id, message_id)
            .unwrap());
        assert_eq!(f.pass(&resumes).await, PassReport::default(), "{gap:?}");

        // The wake-up is delivered after the turn the message started.
        drop(claim);
        f.complete(&f.parent.id);
        assert_eq!(f.pass(&resumes).await, delivered_to(&f), "{gap:?}");
        assert_eq!(resumes.sessions(), vec![f.parent.id.clone()], "{gap:?}");
    }
}

/// An answer to the launch offer restarts sessions and moves the check-ins
/// that would report them (`sessions_restarting`). One moved while a pass
/// is between finding it due and claiming its session is not delivered on
/// the time it had: it waits for the time it was moved to.
#[tokio::test]
async fn a_check_in_moved_on_between_the_decision_and_the_claim_is_not_delivered() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let check_in_at = wakeup.check_in_at.expect("a default check-in");
    let moved_to = check_in_at + 30 * 60_000;
    let resumes = Resumes::default();

    let report = f
        .pass_with_gap(&resumes, check_in_at, || {
            let moved =
                super::super::defer_check_ins(&f.store, std::slice::from_ref(&child.id), moved_to);
            assert_eq!(moved, vec![f.parent.id.clone()]);
        })
        .await;

    assert_eq!(report, PassReport::default());
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.status(&f.parent.id), SessionStatus::Completed);
    assert_eq!(
        f.armed().and_then(|armed| armed.check_in_at),
        Some(moved_to)
    );

    // Not before the time it was moved to, and then as the check-in it is.
    let report = f
        .pass_with(&resumes, moved_to - 1, AnswerGate::all_answered())
        .await;
    assert_eq!(report, PassReport::default());
    let report = f
        .pass_with(&resumes, moved_to, AnswerGate::all_answered())
        .await;
    assert_eq!(report, delivered_to(&f));
    assert!(resumes.messages()[0].contains("to check in"));
}

/// The message a session is woken with says why. A check-in whose sessions
/// end before the claim is no longer a check-in: delivered as written, it
/// would report sessions as running that the rows say have ended. It is
/// left for the next pass, which writes the message for what is true.
#[tokio::test]
async fn a_wake_up_due_for_another_reason_at_the_claim_is_left_for_the_next_pass() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let check_in_at = wakeup.check_in_at.expect("a default check-in");
    let resumes = Resumes::default();

    let report = f
        .pass_with_gap(&resumes, check_in_at, || f.complete(&child.id))
        .await;
    assert_eq!(report, PassReport::default());
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.armed(), Some(wakeup));

    let report = f
        .pass_with(&resumes, check_in_at, AnswerGate::all_answered())
        .await;
    assert_eq!(report, delivered_to(&f));
    let message = &resumes.messages()[0];
    assert!(message.contains("every repo session you asked to be woken for has ended"));
    assert!(!message.contains("to check in"));
}

/// With nothing changed in between, the second decision is the first, and
/// the wake-up is delivered: on its condition, and on a check-in.
#[tokio::test]
async fn a_wake_up_that_is_still_due_at_the_claim_is_delivered() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let check_in_at = wakeup.check_in_at.expect("a default check-in");
    let resumes = Resumes::default();
    let reached = std::cell::Cell::new(0);
    let gap = || reached.set(reached.get() + 1);

    assert_eq!(
        f.pass_with_gap(&resumes, check_in_at, gap).await,
        delivered_to(&f)
    );
    assert!(resumes.messages()[0].contains("to check in"));

    f.complete(&f.parent.id);
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    assert_eq!(
        f.pass_with_gap(&resumes, store::now_timestamp(), gap).await,
        delivered_to(&f)
    );
    assert!(resumes.messages()[1].contains("has ended"));
    assert_eq!(reached.get(), 2);
}

// =============================================================================
// Delivery
// =============================================================================

/// A delivery whose decision still stands at the claim, whatever the rows
/// say by then: these tests are about the claim's own conditions.
fn as_decided(_: &store::WakeupSnapshot) -> bool {
    true
}

/// Something else resumed the session between the decision and the claim
/// (the user's message, the follow-up drain, another Staged process). The
/// claim has one winner; a wake-up that loses stays armed.
#[tokio::test]
async fn a_lost_claim_leaves_the_wake_up_armed() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let decided_on = f.store.get_session(&f.parent.id).unwrap().unwrap();
    let resumes = Resumes::default();

    assert!(f.store.transition_to_running(&f.parent.id).unwrap());
    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        decided_on,
        "wake up".to_string(),
        as_decided,
        resumes.recorder(),
    )
    .await;

    assert!(matches!(delivery, Delivery::Deferred(_)), "{delivery:?}");
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.armed(), Some(wakeup));

    // After the turn that won, the wake-up is delivered.
    f.complete(&f.parent.id);
    assert_eq!(f.pass(&resumes).await, delivered_to(&f));
}

/// The waiting session's run ended stopped or failed between the decision
/// and the claim. A plain resume claim takes any row that is not running,
/// and would wake a session whose wake-up is about to be removed. This claim
/// is refused, and the next pass removes the wake-up.
#[tokio::test]
async fn a_session_that_stopped_or_failed_since_the_decision_is_not_woken() {
    for (status, reason) in [
        (SessionStatus::Cancelled, CompletionReason::Interrupted),
        (SessionStatus::Error, CompletionReason::Crashed),
    ] {
        let f = fixture();
        let (child, target) = f.note_child();
        let wakeup = f.arm(WakeupMode::All, &[&target]);
        f.complete(&child.id);
        let decided_on = f.store.get_session(&f.parent.id).unwrap().unwrap();
        assert_eq!(decided_on.status, SessionStatus::Completed);
        let resumes = Resumes::default();

        // Another Staged process ran the session and it was stopped there.
        run_parent_turn(&f, status.clone(), reason);
        let delivery = deliver(
            &f.store,
            &f.registry,
            &wakeup,
            decided_on,
            "wake up".to_string(),
            as_decided,
            resumes.recorder(),
        )
        .await;

        assert!(matches!(delivery, Delivery::Deferred(_)), "{delivery:?}");
        assert!(resumes.sessions().is_empty(), "{status:?}");
        assert_eq!(f.status(&f.parent.id), status);
        assert!(!f.registry.is_live(&f.parent.id));

        assert_eq!(f.pass(&resumes).await, dropped_for(&f), "{status:?}");
        assert!(resumes.sessions().is_empty());
    }
}

/// "Stop waiting" landed between the decision and the claim. The user asked
/// for no turn; the claim is conditional on the wake-up still being armed,
/// so none is started.
#[tokio::test]
async fn stop_waiting_after_the_decision_wins_over_the_delivery() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let decided_on = f.store.get_session(&f.parent.id).unwrap().unwrap();
    let resumes = Resumes::default();

    assert!(f.store.delete_session_wakeup(&f.parent.id).unwrap());
    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        decided_on.clone(),
        "wake up".to_string(),
        as_decided,
        resumes.recorder(),
    )
    .await;

    assert!(matches!(delivery, Delivery::Deferred(_)), "{delivery:?}");
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.status(&f.parent.id), SessionStatus::Completed);
    assert_eq!(f.armed(), None);

    // Nor does a wake-up the session armed since get claimed on the strength
    // of the old decision; it is delivered when its own turn comes.
    let (_next, next_target) = f.note_child();
    let rearmed = arm(
        &f.store,
        &AnswerGate::all_answered(),
        super::WakeupRequest {
            session_id: f.parent.id.clone(),
            mode: WakeupMode::All,
            targets: vec![next_target],
            check_in_after_minutes: None,
        },
        wakeup.created_at + 1,
    );
    assert!(matches!(rearmed, Ok(ArmOutcome::Armed { .. })));
    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        decided_on,
        "wake up".to_string(),
        as_decided,
        resumes.recorder(),
    )
    .await;
    assert!(matches!(delivery, Delivery::Deferred(_)), "{delivery:?}");
    assert!(resumes.sessions().is_empty());
    assert!(f.armed().is_some());
}

#[tokio::test]
async fn a_resume_that_fails_takes_the_wake_up_with_it() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let session = f.store.get_session(&f.parent.id).unwrap().unwrap();

    let store = f.store.clone();
    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        session,
        "wake up".to_string(),
        as_decided,
        |claim: ClaimedResume, _message| async move {
            // What the real resume does when it cannot prepare or launch:
            // the failure is recorded on the row.
            end(
                &store,
                &claim.session.id,
                SessionStatus::Error,
                CompletionReason::Crashed,
            );
            Err("the agent could not be started".to_string())
        },
    )
    .await;

    assert_eq!(
        delivery,
        Delivery::Failed("the agent could not be started".to_string())
    );
    assert_eq!(f.armed(), None);
    assert_eq!(f.status(&f.parent.id), SessionStatus::Error);
}

/// The woken turn can end before the delivery has come back from launching
/// it. The delivery used to remove the wake-up only then, so that turn ended
/// with the wake-up it was woken by still armed: it read as a turn that ends
/// waiting, and the session was never recorded as finished. The claim
/// removes it now, so there is nothing of it left while the turn runs.
#[tokio::test]
async fn a_woken_turn_that_ends_before_the_delivery_is_done_has_finished() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    f.set_finished_at(&f.parent.id, None);
    f.complete(&child.id);
    let session = f.store.get_session(&f.parent.id).unwrap().unwrap();

    let before = store::now_timestamp();
    let store = f.store.clone();
    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        session,
        "wake up".to_string(),
        as_decided,
        |claim: ClaimedResume, _message| async move {
            // The whole turn, inside the launch: it ends before the
            // delivery gets to anything it does after the resume.
            assert_eq!(store.get_session_wakeup(&claim.session.id).unwrap(), None);
            end(
                &store,
                &claim.session.id,
                SessionStatus::Completed,
                CompletionReason::TurnComplete,
            );
            assert!(store.session_finished_at(&claim.session.id).is_some());
            Ok(())
        },
    )
    .await;

    assert_eq!(delivery, Delivery::Delivered);
    assert_eq!(f.armed(), None);
    let finished_at = f.finished_at(&f.parent.id).expect("finished");
    assert!(finished_at >= before);
    // And nothing is left for a pass to deliver a second time.
    let resumes = Resumes::default();
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert!(resumes.sessions().is_empty());
}

/// The woken turn can arm a new wake-up before the delivery has made its
/// own removal. That removal is by arming, so the new one survives.
#[tokio::test]
async fn a_wake_up_armed_by_the_woken_turn_survives_the_delivery() {
    let f = fixture();
    let (child, target) = f.note_child();
    let (_next_child, next_target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let session = f.store.get_session(&f.parent.id).unwrap().unwrap();

    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        session,
        "wake up".to_string(),
        as_decided,
        |_claim: ClaimedResume, _message| {
            let rearmed = arm(
                &f.store,
                &AnswerGate::all_answered(),
                super::WakeupRequest {
                    session_id: f.parent.id.clone(),
                    mode: WakeupMode::Any,
                    targets: vec![next_target.clone()],
                    check_in_after_minutes: None,
                },
                wakeup.created_at + 1,
            );
            assert!(matches!(rearmed, Ok(ArmOutcome::Armed { .. })));
            std::future::ready(Ok(()))
        },
    )
    .await;

    assert_eq!(delivery, Delivery::Delivered);
    let armed = f.armed().expect("the new wake-up");
    assert_eq!(armed.mode, WakeupMode::Any);
    assert_eq!(armed.targets, vec![next_target]);
}
