//! What a pass says it left armed, which is what the process activity's
//! hold for armed wake-ups follows (`process_activity::settle_armed_wakeups`).

use std::cell::Cell;

use super::super::arm::{arm, ArmOutcome};
use super::super::pass::{run_pass, PassEnv};
use super::pass::run_parent_turn;
use super::{fixture, Fixture, Resumes, GUIDANCE};
use crate::launch_resume::AnswerGate;
use crate::store::{
    self, CompletionReason, Session, SessionStatus, WakeupArtifactKind, WakeupMode,
};

/// Run a pass and return the count it reported, or `None` if it reported
/// none.
async fn left_armed(f: &Fixture, resumes: &Resumes, quitting: bool) -> Option<usize> {
    let reported = Cell::new(None);
    run_pass(
        &f.store,
        &f.registry,
        PassEnv {
            now: store::now_timestamp(),
            check_ins_from: 0,
            gate: AnswerGate::all_answered,
            note_guidance: |_: &Session| GUIDANCE.to_string(),
            quitting: || quitting,
            left_armed: |armed| {
                assert_eq!(reported.replace(Some(armed)), None, "reported twice");
            },
        },
        resumes.recorder(),
    )
    .await;
    reported.get()
}

#[tokio::test]
async fn a_waiting_wake_up_is_left_armed_and_a_delivered_one_is_not() {
    let f = fixture();
    let resumes = Resumes::default();
    assert_eq!(left_armed(&f, &resumes, false).await, Some(0), "none armed");

    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    assert_eq!(left_armed(&f, &resumes, false).await, Some(1));

    f.complete(&child.id);
    assert_eq!(left_armed(&f, &resumes, false).await, Some(0));
    assert_eq!(resumes.sessions(), vec![f.parent.id.clone()]);
}

#[tokio::test]
async fn a_wake_up_removed_without_waking_is_not_left_armed() {
    let f = fixture();
    let (_child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    let resumes = Resumes::default();

    // The user stops the session's next turn, which ends its wait.
    run_parent_turn(&f, SessionStatus::Cancelled, CompletionReason::Interrupted);
    assert_eq!(left_armed(&f, &resumes, false).await, Some(0));
    assert_eq!(f.armed(), None);
}

/// A wake-up that is due but could not be delivered yet is still a promise
/// to start a session.
#[tokio::test]
async fn a_due_wake_up_the_runner_still_holds_is_left_armed() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let resumes = Resumes::default();

    let hold = f.registry.hold(&f.parent.id);
    assert_eq!(left_armed(&f, &resumes, false).await, Some(1));

    drop(hold);
    assert_eq!(left_armed(&f, &resumes, false).await, Some(0));
}

#[tokio::test]
async fn each_session_s_wake_up_is_counted_once() {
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
    assert_eq!(left_armed(&f, &resumes, false).await, Some(2));

    // The first is delivered; the second still waits.
    f.complete(&child.id);
    assert_eq!(left_armed(&f, &resumes, false).await, Some(1));
}

/// A pass that did not look cannot say that nothing is armed: the hold for
/// a wake-up left over a quit stays until the process is gone.
#[tokio::test]
async fn a_pass_that_stops_for_a_quit_reports_nothing() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    let resumes = Resumes::default();

    assert_eq!(left_armed(&f, &resumes, true).await, None);
    assert!(f.armed().is_some());
}
