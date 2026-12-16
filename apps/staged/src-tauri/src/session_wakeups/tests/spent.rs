//! What becomes of a wake-up that was delivered: the row stays armed from
//! the claim until the delivery removes it, and that removal is what records
//! a woken turn that ended first (`Store::spend_session_wakeup_armed_at`).
//!
//! The cases are the ones `deliver`'s module comment lists. The resume here
//! stands in for the whole turn where a test needs it to: whatever it does
//! to the row has happened by the time the delivery makes its removal.

use std::cell::Cell;

use super::super::arm::{arm, ArmOutcome};
use super::super::deliver::{deliver, Delivery};
use super::super::pass::{run_pass, settle_ended_run, EndedRun, PassEnv, PassReport};
use super::pass::{as_decided, run_parent_turn};
use super::{end, fixture, Fixture, Resumes, GUIDANCE};
use crate::launch_resume::AnswerGate;
use crate::session_commands::ClaimedResume;
use crate::store::{
    self, CompletionReason, Session, SessionStatus, SessionWakeup, WakeupMode, WakeupTarget,
};

/// A fixture whose parent waits on a child that has ended: the wake-up, due,
/// and the parent's row as a pass would read it. The parent has only ever
/// ended a turn to wait, so it has no finish recorded.
fn due() -> (Fixture, SessionWakeup, Session) {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    f.set_finished_at(&f.parent.id, None);
    f.complete(&child.id);
    let session = f.store.get_session(&f.parent.id).unwrap().unwrap();
    (f, wakeup, session)
}

/// When the parent's row was last written.
fn updated_at(f: &Fixture) -> i64 {
    f.store
        .get_session(&f.parent.id)
        .unwrap()
        .unwrap()
        .updated_at
}

/// Arm a new wake-up for the parent on `target`, as the woken turn does,
/// after the one it was woken by.
fn rearm(f: &Fixture, woken_by: &SessionWakeup, target: &WakeupTarget) {
    let rearmed = arm(
        &f.store,
        &AnswerGate::all_answered(),
        super::WakeupRequest {
            session_id: f.parent.id.clone(),
            mode: WakeupMode::Any,
            targets: vec![target.clone()],
            check_in_after_minutes: None,
        },
        woken_by.created_at + 1,
    );
    assert!(matches!(rearmed, Ok(ArmOutcome::Armed { .. })));
}

/// The usual order (case 1): the delivery removes the wake-up while the
/// woken turn is still running. Nothing is recorded then; the turn's end is,
/// when it comes, with no wake-up armed.
#[tokio::test]
async fn a_woken_turn_still_running_at_the_removal_is_recorded_when_it_ends() {
    let (f, wakeup, session) = due();
    f.set_finished_at(&f.parent.id, Some(100));
    let resumes = Resumes::default();

    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        session,
        "wake up".to_string(),
        as_decided,
        resumes.recorder(),
    )
    .await;

    assert_eq!(delivery, Delivery::Delivered);
    assert_eq!(f.armed(), None);
    assert_eq!(f.status(&f.parent.id), SessionStatus::Running);
    assert_eq!(f.finished_at(&f.parent.id), Some(100));

    let before = store::now_timestamp();
    f.complete(&f.parent.id);
    let finished_at = f.finished_at(&f.parent.id).expect("finished");
    assert!(finished_at >= before);
}

/// The woken turn can end before the delivery has come back from launching
/// it (case 2). The wake-up it was woken by is still armed then, so the turn
/// reads as one that ends waiting and its end is not recorded. The
/// delivery's removal records it, with the time the turn ended. Without
/// that, the session was never recorded as finished.
#[tokio::test]
async fn a_woken_turn_that_ends_before_the_delivery_is_done_has_finished() {
    let (f, wakeup, session) = due();

    let ended_at = Cell::new(None);
    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        session,
        "wake up".to_string(),
        as_decided,
        |claim: ClaimedResume, _message| {
            // The whole turn, inside the launch: it ends before the
            // delivery gets to anything it does after the resume.
            assert_eq!(f.armed().as_ref(), Some(&wakeup), "armed while it runs");
            end(
                &f.store,
                &claim.session.id,
                SessionStatus::Completed,
                CompletionReason::TurnComplete,
            );
            assert_eq!(f.finished_at(&claim.session.id), None, "read as a wait");
            ended_at.set(Some(updated_at(&f)));
            std::future::ready(Ok(()))
        },
    )
    .await;

    assert_eq!(delivery, Delivery::Delivered);
    assert_eq!(f.armed(), None);
    assert!(ended_at.get().is_some());
    assert_eq!(f.finished_at(&f.parent.id), ended_at.get());
    // And nothing is left for a pass to deliver a second time.
    let resumes = Resumes::default();
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert!(resumes.sessions().is_empty());
}

/// The woken turn can arm a new wake-up before the delivery has made its
/// removal (case 3). The removal is by arming, so the new one survives, and
/// a turn that then ends is the session waiting again: nothing is recorded.
#[tokio::test]
async fn a_wake_up_armed_by_the_woken_turn_survives_the_delivery() {
    let (f, wakeup, session) = due();
    let (_next_child, next_target) = f.note_child();

    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        session,
        "wake up".to_string(),
        as_decided,
        |claim: ClaimedResume, _message| {
            rearm(&f, &wakeup, &next_target);
            end(
                &f.store,
                &claim.session.id,
                SessionStatus::Completed,
                CompletionReason::TurnComplete,
            );
            std::future::ready(Ok(()))
        },
    )
    .await;

    assert_eq!(delivery, Delivery::Delivered);
    let armed = f.armed().expect("the new wake-up");
    assert_eq!(armed.mode, WakeupMode::Any);
    assert_eq!(armed.targets, vec![next_target]);
    assert_eq!(f.finished_at(&f.parent.id), None, "waiting again");
}

/// A resume that fails (case 4) records the failure on the row, which is
/// recorded as a finish when it happens, wake-up or not. The wake-up goes
/// with it, and its removal does not record the failure a second time.
#[tokio::test]
async fn a_resume_that_fails_takes_the_wake_up_with_it() {
    let (f, wakeup, session) = due();

    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        session,
        "wake up".to_string(),
        as_decided,
        |claim: ClaimedResume, _message| {
            // What the real resume does when it cannot prepare or launch:
            // the failure is recorded on the row.
            end(
                &f.store,
                &claim.session.id,
                SessionStatus::Error,
                CompletionReason::Crashed,
            );
            assert_eq!(f.finished_at(&claim.session.id), Some(updated_at(&f)));
            f.set_finished_at(&claim.session.id, Some(100));
            std::future::ready(Err("the agent could not be started".to_string()))
        },
    )
    .await;

    assert_eq!(
        delivery,
        Delivery::Failed("the agent could not be started".to_string())
    );
    assert_eq!(f.armed(), None);
    assert_eq!(f.status(&f.parent.id), SessionStatus::Error);
    assert_eq!(f.finished_at(&f.parent.id), Some(100));
}

/// The user stops the woken turn before the delivery has made its removal
/// (case 5). The runner takes the wake-up away when the run ends, as it
/// does for any stopped run, and the delivery then finds nothing to remove
/// and records nothing: a stop is not a finish, whether the turn was
/// recorded `cancelled` or, for a Stop that landed once its work was done,
/// `completed`.
#[tokio::test]
async fn a_woken_turn_the_user_stops_is_not_recorded_as_finished() {
    for (status, reason) in [
        (SessionStatus::Cancelled, CompletionReason::Interrupted),
        (SessionStatus::Completed, CompletionReason::TurnComplete),
    ] {
        let (f, wakeup, session) = due();

        let delivery = deliver(
            &f.store,
            &f.registry,
            &wakeup,
            session,
            "wake up".to_string(),
            as_decided,
            |claim: ClaimedResume, _message| {
                end(&f.store, &claim.session.id, status.clone(), reason.clone());
                // The runner, with the run over and the Stop it was asked
                // for (`super::super::run_ended`).
                assert_eq!(
                    settle_ended_run(&f.store, &claim.session.id, true),
                    EndedRun::Removed
                );
                std::future::ready(Ok(()))
            },
        )
        .await;

        assert_eq!(delivery, Delivery::Delivered, "{status:?}");
        assert_eq!(f.armed(), None, "{status:?}");
        assert_eq!(f.finished_at(&f.parent.id), None, "{status:?}");
    }
}

/// The process dies between the claim and the launch (case 6): the delivery
/// never gets to its removal. The claim left the wake-up armed, so it is
/// still there at the next launch. The session is ended as an app quit ends
/// one, the wake-up waits through that, and it is delivered after the turn
/// that restarts the session. Removed by the claim, it would have been lost
/// with its message unsent.
#[tokio::test]
async fn a_crash_between_the_claim_and_the_launch_leaves_the_wake_up_armed() {
    let (f, wakeup, session) = due();

    {
        let claimed = tokio::sync::Notify::new();
        let delivery = deliver(
            &f.store,
            &f.registry,
            &wakeup,
            session,
            "wake up".to_string(),
            as_decided,
            |claim: ClaimedResume, _message| {
                let claimed = &claimed;
                async move {
                    // Preparing the resume, and never done: holding the
                    // claim, as the real resume does.
                    let _claim = claim;
                    claimed.notify_one();
                    std::future::pending::<Result<(), String>>().await
                }
            },
        );
        tokio::pin!(delivery);
        tokio::select! {
            delivery = &mut delivery => panic!("the resume never returns: {delivery:?}"),
            () = claimed.notified() => {}
        }
        // The process is gone: nothing of the delivery runs past here.
    }
    assert_eq!(f.status(&f.parent.id), SessionStatus::Running);
    assert_eq!(f.armed().as_ref(), Some(&wakeup));

    // The next launch ends the row its dead owner left `running`.
    end(
        &f.store,
        &f.parent.id,
        SessionStatus::Error,
        CompletionReason::AppQuit,
    );
    let resumes = Resumes::default();
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    assert_eq!(f.armed().as_ref(), Some(&wakeup));
    assert_eq!(f.finished_at(&f.parent.id), None);

    // Launch resume, or the user, runs it again. That turn ends with the
    // wake-up still to be delivered, so it is not the session's finish.
    run_parent_turn(&f, SessionStatus::Completed, CompletionReason::TurnComplete);
    assert_eq!(f.finished_at(&f.parent.id), None);

    // Delivered, this time to the end.
    let report = f.pass(&resumes).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
    assert_eq!(resumes.sessions(), vec![f.parent.id.clone()]);
    assert_eq!(f.armed(), None);
    let before = store::now_timestamp();
    f.complete(&f.parent.id);
    let finished_at = f.finished_at(&f.parent.id).expect("finished");
    assert!(finished_at >= before);
}

/// The app quits between the claim and the launch, with the process still
/// there to finish the delivery (case 6). A pass delivers nothing once the
/// app is quitting, but the quit can begin after that was asked. The launch
/// is then refused: the row is ended as the quit ends one and the resume
/// returns as if the turn had started
/// (`SessionStartOutcome::RefusedShuttingDown`). The message was never
/// sent, so the wake-up stays armed and the pass does not count the session
/// as woken.
#[tokio::test]
async fn a_quit_between_the_claim_and_the_launch_leaves_the_wake_up_armed() {
    let (f, wakeup, _session) = due();

    let left_armed = Cell::new(None);
    let report = run_pass(
        &f.store,
        &f.registry,
        PassEnv {
            now: store::now_timestamp(),
            check_ins_from: 0,
            gate: AnswerGate::all_answered,
            note_guidance: |_: &Session| GUIDANCE.to_string(),
            // Not quitting when the pass asks; quitting by the launch.
            quitting: || false,
            left_armed: |armed| left_armed.set(Some(armed)),
        },
        |claim: ClaimedResume, _message| {
            end(
                &f.store,
                &claim.session.id,
                SessionStatus::Cancelled,
                CompletionReason::AppQuit,
            );
            std::future::ready(Ok(()))
        },
    )
    .await;

    assert_eq!(report, PassReport::default());
    assert_eq!(left_armed.get(), Some(1));
    assert_eq!(f.armed().as_ref(), Some(&wakeup));
    assert_eq!(f.finished_at(&f.parent.id), None);

    // At the next launch the wake-up waits for the session's next turn, and
    // is delivered after it.
    let resumes = Resumes::default();
    assert_eq!(f.pass(&resumes).await, PassReport::default());
    run_parent_turn(&f, SessionStatus::Completed, CompletionReason::TurnComplete);
    assert_eq!(f.finished_at(&f.parent.id), None);
    let report = f.pass(&resumes).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
    assert_eq!(f.armed(), None);
}

/// A turn that did start, and that the quit cut off before the delivery had
/// removed its wake-up, keeps the wake-up the same way: the row cannot say
/// how far the turn got. The session is woken again after the turn that
/// restarts it, which is the price of never losing a wake-up.
#[tokio::test]
async fn a_woken_turn_the_quit_cuts_off_keeps_its_wake_up() {
    let (f, wakeup, session) = due();

    let delivery = deliver(
        &f.store,
        &f.registry,
        &wakeup,
        session,
        "wake up".to_string(),
        as_decided,
        |claim: ClaimedResume, _message| {
            end(
                &f.store,
                &claim.session.id,
                SessionStatus::Cancelled,
                CompletionReason::AppQuit,
            );
            // The quit is not a Stop, and the runner keeps the wake-up.
            assert_eq!(
                settle_ended_run(&f.store, &claim.session.id, false),
                EndedRun::Armed
            );
            std::future::ready(Ok(()))
        },
    )
    .await;

    assert!(matches!(delivery, Delivery::Deferred(_)), "{delivery:?}");
    assert_eq!(f.armed().as_ref(), Some(&wakeup));
    assert_eq!(f.finished_at(&f.parent.id), None);
}
