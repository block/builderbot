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
                gate: AnswerGate::all_answered,
                note_guidance: |_: &Session| GUIDANCE.to_string(),
                quitting: || quitting.load(Ordering::SeqCst),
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
            gate: AnswerGate::all_answered,
            note_guidance: |_: &Session| GUIDANCE.to_string(),
            // Not quitting when the pass starts; quitting from then on.
            quitting: || asked.swap(true, Ordering::SeqCst),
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
        (SessionStatus::Completed, CompletionReason::HoldStopped),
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

#[tokio::test]
async fn a_session_that_cannot_be_resumed_loses_its_wake_up() {
    let f = fixture();
    // No agent conversation to load: nothing a later attempt could resume.
    let unresumable = Session::new_running("No conversation", std::path::Path::new("/tmp"));
    f.store.create_session(&unresumable).unwrap();
    f.complete(&unresumable.id);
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
    f.complete(&child.id);
    let resumes = Resumes::default();

    let report = f.pass(&resumes).await;
    assert_eq!(report.dropped, vec![unresumable.id.clone()]);
    assert!(report.delivered.is_empty());
    assert!(resumes.sessions().is_empty());
    assert_eq!(f.store.get_session_wakeup(&unresumable.id).unwrap(), None);
    assert_eq!(f.status(&unresumable.id), SessionStatus::Completed);
}

// =============================================================================
// Delivery
// =============================================================================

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

/// The woken turn can arm a new wake-up before the delivery has removed the
/// old row. The removal is by arming, so the new one survives.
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
