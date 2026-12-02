//! A launch after a quit: a wake-up armed before the quit, sessions the
//! quit ended, and the launch offer that decides whether they run again.

use tauri::Manager;

use super::super::evaluate::MIN_CHECK_IN_MINUTES;
use super::super::pass::PassReport;
use super::{end, fixture, Fixture, Resumes};
use crate::launch_resume::answer::CHECK_IN_HOLD_CAP_MS;
use crate::launch_resume::{self, LaunchResumeState};
use crate::store::{CompletionReason, SessionStatus, WakeupMode, WakeupTarget};

fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app")
}

const HOUR: i64 = 3_600_000;

type Relaunched = (
    Fixture,
    tauri::App<tauri::test::MockRuntime>,
    [(String, WakeupTarget); 2],
);

/// The parent armed for two children, both cut off by a quit, and the next
/// launch's offer detected.
fn relaunched(mode: WakeupMode) -> Relaunched {
    relaunched_after(mode, 0)
}

/// [`relaunched`] with the wake-up armed `armed_ago` ms before now. Five
/// hours ago, its four-hour check-in fell due an hour ago, while Staged was
/// closed.
fn relaunched_after(mode: WakeupMode, armed_ago: i64) -> Relaunched {
    let f = fixture();
    let (first, first_target) = f.note_child();
    let (second, second_target) = f.note_child();
    f.arm_at(
        mode,
        &[&first_target, &second_target],
        crate::store::now_timestamp() - armed_ago,
    );
    for child in [&first, &second] {
        end(
            &f.store,
            &child.id,
            SessionStatus::Cancelled,
            CompletionReason::AppQuit,
        );
    }

    let app = mock_app();
    app.manage(LaunchResumeState::default());
    launch_resume::detect_at_launch(app.handle(), &f.store);
    assert!(
        app.state::<LaunchResumeState>().offer().is_some(),
        "the launch should offer the two sessions"
    );
    (
        f,
        app,
        [(first.id, first_target), (second.id, second_target)],
    )
}

async fn pass(
    f: &Fixture,
    app: &tauri::App<tauri::test::MockRuntime>,
    resumes: &Resumes,
) -> PassReport {
    f.pass_with(
        resumes,
        crate::store::now_timestamp(),
        launch_resume::answer_gate(app.handle()),
    )
    .await
}

/// Sessions the quit ended read `cancelled`, and are not the end of the
/// story while the offer is open: the wake-up waits, in either mode.
#[tokio::test]
async fn a_wake_up_waits_while_the_launch_offer_is_open() {
    for mode in [WakeupMode::All, WakeupMode::Any] {
        let (f, app, _children) = relaunched(mode);
        let resumes = Resumes::default();

        assert_eq!(pass(&f, &app, &resumes).await, PassReport::default());
        assert!(resumes.sessions().is_empty());
        assert!(f.armed().is_some());
    }
}

/// The wake-up's check-in passed while Staged was closed. It is not
/// delivered while the offer is open: the turn would start before the user
/// has said whether the sessions run again, and an agent that started
/// replacements would double the work an accepted offer restarts.
///
/// Nor is it delivered the moment the sessions are restarted. It used to
/// be: the check-in was as overdue as before, the hold ended with the
/// restart, and the session was woken to be told its sessions were `queued`
/// with activity under a minute ago. The answer now moves the check-in on,
/// so the restarted sessions get the shortest wait a session can ask for
/// before anyone is told how they stand.
#[tokio::test]
async fn an_overdue_check_in_waits_for_the_offer_and_then_for_the_restarted_sessions() {
    let (f, app, children) = relaunched_after(WakeupMode::All, 5 * HOUR);
    let resumes = Resumes::default();
    let state = app.state::<LaunchResumeState>();
    let ids: Vec<String> = children.iter().map(|(id, _)| id.clone()).collect();
    let launched = crate::store::now_timestamp();
    let overdue = f.armed().unwrap().check_in_at.expect("a default check-in");
    assert!(
        overdue < launched,
        "the check-in fell due before the launch"
    );
    let pass_at = |now: i64| {
        let gate = launch_resume::answer_gate(app.handle());
        f.pass_with(&resumes, now, gate)
    };

    assert_eq!(pass_at(launched).await, PassReport::default());
    assert!(resumes.sessions().is_empty());
    assert!(f.armed().is_some());

    // Accepted: the check-in moves on before the offer is cleared, and is
    // not delivered while the sessions are being restarted.
    assert!(launch_resume::begin_answer(app.handle(), Some(&f.store), &ids).is_some());
    let deferred = f.armed().unwrap().check_in_at.unwrap();
    assert!(deferred >= launched + i64::from(MIN_CHECK_IN_MINUTES) * 60_000);
    assert_eq!(pass_at(launched).await, PassReport::default());

    // Restarted. Nothing is delivered on the strength of the old check-in.
    for id in &ids {
        assert!(f.store.transition_app_quit_to_queued(id).unwrap());
    }
    state.finish_restart(&ids);
    assert_eq!(
        pass_at(crate::store::now_timestamp()).await,
        PassReport::default()
    );
    assert_eq!(pass_at(deferred - 1).await, PassReport::default());
    assert!(resumes.sessions().is_empty());

    // The check-in itself is not lost: it comes when the new time does.
    let report = pass_at(deferred).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
    let message = &resumes.messages()[0];
    assert!(message.contains("to check in"));
    assert_eq!(message.matches("): queued").count(), 2);
}

/// Nobody answers the offer: Staged was relaunched unattended and is used
/// from a browser, where the offer cannot be answered. The hold on the
/// check-in ends an hour after the launch. Without that end the wake-up
/// waited for as long as the offer stayed open, its condition and its
/// check-in both waiting on an answer that was not coming.
#[tokio::test]
async fn an_offer_nobody_answers_holds_a_check_in_for_an_hour_and_no_longer() {
    let before_launch = crate::store::now_timestamp();
    let (f, app, _children) = relaunched_after(WakeupMode::All, 5 * HOUR);
    let after_launch = crate::store::now_timestamp();
    let resumes = Resumes::default();
    let pass_at = |now: i64| {
        let gate = launch_resume::answer_gate(app.handle());
        f.pass_with(&resumes, now, gate)
    };

    assert_eq!(
        pass_at(before_launch + CHECK_IN_HOLD_CAP_MS - 1).await,
        PassReport::default()
    );
    assert!(resumes.sessions().is_empty());

    let report = pass_at(after_launch + CHECK_IN_HOLD_CAP_MS).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
    let message = &resumes.messages()[0];
    assert!(message.contains("to check in"));
    // The sessions are reported for what they are: not ended, and why.
    assert_eq!(message.matches("it may be restarted").count(), 2);
}

/// A session ended `app_quit` after this launch built its offer (the
/// dead-owner sweep, another Staged process's quit) is newer than the marker
/// and in no offer here. Nothing answers for it before the next launch, so
/// the check-in is what releases a wake-up waiting on it.
#[tokio::test]
async fn a_check_in_is_delivered_for_a_quit_ended_session_no_offer_covers() {
    let f = fixture();
    let (child, target) = f.note_child();
    let wakeup = f.arm(WakeupMode::All, &[&target]);
    let app = mock_app();
    app.manage(LaunchResumeState::default());
    // Nothing to offer at launch; the session is ended afterwards.
    launch_resume::detect_at_launch(app.handle(), &f.store);
    assert!(app.state::<LaunchResumeState>().offer().is_none());
    end(
        &f.store,
        &child.id,
        SessionStatus::Error,
        CompletionReason::AppQuit,
    );
    let resumes = Resumes::default();
    let check_in_at = wakeup.check_in_at.expect("a default check-in");

    let waiting = f
        .pass_with(
            &resumes,
            check_in_at - 1,
            launch_resume::answer_gate(app.handle()),
        )
        .await;
    assert_eq!(waiting, PassReport::default());

    let report = f
        .pass_with(
            &resumes,
            check_in_at,
            launch_resume::answer_gate(app.handle()),
        )
        .await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
    assert!(resumes.messages()[0].contains("to check in"));
}

/// The user declines the offer: the sessions stay as the quit left them,
/// and that is now their end.
#[tokio::test]
async fn declining_the_offer_delivers_the_wake_up() {
    let (f, app, _children) = relaunched(WakeupMode::All);
    let resumes = Resumes::default();

    assert!(launch_resume::begin_answer(app.handle(), Some(&f.store), &[]).is_some());

    let report = pass(&f, &app, &resumes).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
    let message = &resumes.messages()[0];
    assert_eq!(
        message.matches("): cancelled, reason `app_quit`").count(),
        2
    );
    assert!(!message.contains("may be restarted"));
}

/// The user accepts: the answer is recorded first and the sessions are
/// restarted afterwards. In between they still read as the quit left them,
/// with the offer answered; the wake-up must not take that for their end.
#[tokio::test]
async fn accepting_the_offer_keeps_the_wake_up_waiting_for_the_restarted_sessions() {
    let (f, app, children) = relaunched(WakeupMode::All);
    let resumes = Resumes::default();
    let state = app.state::<LaunchResumeState>();
    let ids: Vec<String> = children.iter().map(|(id, _)| id.clone()).collect();

    // The answer, as `resume_interrupted_sessions` gives it: the sessions
    // being restarted are announced before the marker moves.
    assert!(launch_resume::begin_answer(app.handle(), Some(&f.store), &ids).is_some());
    assert_eq!(pass(&f, &app, &resumes).await, PassReport::default());

    // The run puts the first back on its branch queue and leaves the second
    // (say it could not be resumed).
    assert!(f.store.transition_app_quit_to_queued(&ids[0]).unwrap());
    assert_eq!(pass(&f, &app, &resumes).await, PassReport::default());
    state.finish_restart(&ids);

    // Now the second really has ended, and the first is at work again.
    assert_eq!(pass(&f, &app, &resumes).await, PassReport::default());
    assert!(f.armed().is_some());

    assert!(f.store.transition_queued_to_running(&ids[0]).unwrap());
    f.complete(&ids[0]);
    let report = pass(&f, &app, &resumes).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
    let message = &resumes.messages()[0];
    assert!(message.contains("): completed, reason `turn_complete`"));
    assert!(message.contains("): cancelled, reason `app_quit`"));
}

/// With `any`, the session that was not restarted ends the wait as soon as
/// the restart run is over, and the one that was is reported as running.
#[tokio::test]
async fn an_any_wake_up_fires_for_the_session_the_restart_left_behind() {
    let (f, app, children) = relaunched(WakeupMode::Any);
    let resumes = Resumes::default();
    let state = app.state::<LaunchResumeState>();
    let ids: Vec<String> = children.iter().map(|(id, _)| id.clone()).collect();

    assert!(launch_resume::begin_answer(app.handle(), Some(&f.store), &ids).is_some());
    assert!(f.store.transition_app_quit_to_queued(&ids[0]).unwrap());
    assert_eq!(pass(&f, &app, &resumes).await, PassReport::default());

    state.finish_restart(&ids);
    let report = pass(&f, &app, &resumes).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
    let message = &resumes.messages()[0];
    assert!(message.contains("): queued"));
    assert!(message.contains("): cancelled, reason `app_quit`"));
}

/// The waiting session itself was mid-turn at the quit. Its wake-up is kept
/// through the offer and delivered after the turn launch resume gives it.
#[tokio::test]
async fn a_waiting_session_the_quit_cut_off_is_woken_after_it_runs_again() {
    let f = fixture();
    let (child, target) = f.note_child();
    f.arm(WakeupMode::All, &[&target]);
    f.complete(&child.id);
    assert!(f.store.transition_to_running(&f.parent.id).unwrap());
    end(
        &f.store,
        &f.parent.id,
        SessionStatus::Cancelled,
        CompletionReason::AppQuit,
    );
    let app = mock_app();
    app.manage(LaunchResumeState::default());
    launch_resume::detect_at_launch(app.handle(), &f.store);
    let resumes = Resumes::default();

    assert_eq!(pass(&f, &app, &resumes).await, PassReport::default());
    assert!(f.armed().is_some());

    assert!(f.store.transition_to_running(&f.parent.id).unwrap());
    f.complete(&f.parent.id);
    let report = pass(&f, &app, &resumes).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
}
