//! A launch after a quit: a wake-up armed before the quit, sessions the
//! quit ended, and the launch offer that decides whether they run again.

use tauri::Manager;

use super::super::pass::PassReport;
use super::{end, fixture, Fixture, Resumes};
use crate::launch_resume::{self, LaunchResumeState};
use crate::store::{CompletionReason, SessionStatus, WakeupMode, WakeupTarget};

fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app")
}

/// The parent armed for two children, both cut off by a quit, and the next
/// launch's offer detected.
fn relaunched(
    mode: WakeupMode,
) -> (
    Fixture,
    tauri::App<tauri::test::MockRuntime>,
    [(String, WakeupTarget); 2],
) {
    let f = fixture();
    let (first, first_target) = f.note_child();
    let (second, second_target) = f.note_child();
    f.arm(mode, &[&first_target, &second_target]);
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
#[tokio::test]
async fn an_overdue_check_in_waits_for_the_launch_offer_to_be_answered() {
    let (f, app, children) = relaunched(WakeupMode::All);
    let resumes = Resumes::default();
    let state = app.state::<LaunchResumeState>();
    let ids: Vec<String> = children.iter().map(|(id, _)| id.clone()).collect();
    let overdue = f.armed().unwrap().check_in_at.expect("a default check-in") + 3_600_000;
    let pass_at = |now: i64| {
        let gate = launch_resume::answer_gate(app.handle());
        f.pass_with(&resumes, now, gate)
    };

    assert_eq!(pass_at(overdue).await, PassReport::default());
    assert!(resumes.sessions().is_empty());
    assert!(f.armed().is_some());

    // Accepted: still held while the sessions are being restarted.
    state.begin_restart(&ids);
    assert!(state.take_handled().is_some());
    assert_eq!(pass_at(overdue).await, PassReport::default());
    assert!(resumes.sessions().is_empty());

    // Restarted. The check-in is as overdue as it was, and is delivered now
    // with states that mean something.
    for id in &ids {
        assert!(f.store.transition_app_quit_to_queued(id).unwrap());
    }
    state.finish_restart(&ids);
    let report = pass_at(overdue).await;
    assert_eq!(report.delivered, vec![f.parent.id.clone()]);
    let message = &resumes.messages()[0];
    assert!(message.contains("to check in"));
    assert_eq!(message.matches("): queued").count(), 2);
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
    let state = app.state::<LaunchResumeState>();

    assert!(state.take_handled().is_some());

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
    state.begin_restart(&ids);
    assert!(state.take_handled().is_some());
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

    state.begin_restart(&ids);
    assert!(state.take_handled().is_some());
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
