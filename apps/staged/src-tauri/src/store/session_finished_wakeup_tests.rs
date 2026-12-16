//! What a wake-up going away does to whether its session has finished
//! (`sessions.finished_at`, migration 0060). A turn that ends `completed`
//! with a wake-up armed is the session waiting, so each way the row can go
//! (delivered, given up on, called off) says something different about the
//! turn before it (`store::session_wakeups`).
//!
//! The rule itself is in `session_finished_tests`.

use std::collections::BTreeMap;

use rusqlite::params;

use super::models::{CompletionReason, IndependentPhase, Session, SessionStatus};
use super::project_activity::tests::{
    activity, arm_wakeup, assert_finished_since, branch_session, child_session, complete, end,
    finished_at, fixture, project_session, set_finished_at, Fixture,
};
use super::{
    now_timestamp, SessionWakeup, SpentWakeup, WakeupArtifactKind, WakeupMode, WakeupTarget,
};

/// A project session that ended its turn waiting on a repo session it
/// started, which has since ended, and the time its wake-up was armed.
fn waiting_on_an_ended_child(f: &Fixture) -> (Session, i64) {
    let parent = project_session(f);
    let child = child_session(f, &parent);
    arm_wakeup(f, &parent, &child);
    complete(f, &parent);
    complete(f, &child);
    assert_eq!(finished_at(f, &parent), None, "waiting");
    let armed_at = f
        .store
        .get_session_wakeup(&parent.id)
        .unwrap()
        .expect("armed")
        .created_at;
    (parent, armed_at)
}

/// Claim the waiting session for the resume that delivers its wake-up, as
/// a delivery does. The claim leaves the wake-up armed: the delivery removes
/// it afterwards ([`Store::spend_session_wakeup_armed_at`]).
fn wake(f: &Fixture, parent: &Session, armed_at: i64) {
    assert!(f
        .store
        .transition_to_running_for_wakeup(&parent.id, None, armed_at, |_| true)
        .unwrap());
    let armed = f.store.get_session_wakeup(&parent.id).unwrap();
    assert_eq!(armed.map(|wakeup| wakeup.created_at), Some(armed_at));
}

/// The delivery's removal of the wake-up it acted on.
fn spend(f: &Fixture, parent: &Session, armed_at: i64) -> SpentWakeup {
    f.store
        .spend_session_wakeup_armed_at(&parent.id, armed_at)
        .unwrap()
}

/// Put the row's last write at `at`, far below the wall clock, so that a
/// finish taken from it can be told from one taken from the clock.
fn set_updated_at(f: &Fixture, session: &Session, at: i64) {
    let rows = f
        .store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
            params![at, session.id],
        )
        .unwrap();
    assert_eq!(rows, 1);
}

/// A delivery claims the session, launches its resume, and only then
/// removes the wake-up, as background store work that can wait a long time
/// on a loaded machine. The woken turn can end first. It ends with the
/// wake-up it was woken by still armed, so the trigger reads it as a turn
/// that ends waiting, and nothing used to record it as finished. The
/// removal does, with the time the turn ended.
#[test]
fn a_woken_turn_that_ends_before_the_delivery_removes_the_wake_up_counts() {
    let f = fixture();
    let (parent, armed_at) = waiting_on_an_ended_child(&f);
    wake(&f, &parent, armed_at);

    // The turn it was woken for ends, with nothing left to wait on, before
    // the delivery has made its removal.
    complete(&f, &parent);
    assert_eq!(finished_at(&f, &parent), None, "read as a wait");
    assert_eq!(activity(&f.store), BTreeMap::new());
    set_updated_at(&f, &parent, 5_000);

    let raises = f.store.session_status_signal().raises();
    assert_eq!(spend(&f, &parent, armed_at), SpentWakeup::Removed);

    assert_eq!(f.store.get_session_wakeup(&parent.id).unwrap(), None);
    assert!(f.store.session_status_signal().raises() > raises);
    // When the turn ended, not when the removal got its turn.
    assert_eq!(finished_at(&f, &parent), Some(5_000));
    assert_eq!(
        activity(&f.store),
        BTreeMap::from([(f.project.id.clone(), 5_000)])
    );

    // Once: there is nothing left to remove, and nothing more is recorded.
    set_finished_at(&f, &parent, 100);
    assert_eq!(spend(&f, &parent, armed_at), SpentWakeup::NotArmed);
    assert_eq!(finished_at(&f, &parent), Some(100));
}

/// The usual order: the removal runs while the woken turn is still running.
/// It records nothing, and the turn's end is stamped by the trigger, with
/// no wake-up armed.
#[test]
fn a_wake_up_removed_while_the_woken_turn_runs_leaves_its_end_to_the_trigger() {
    let f = fixture();
    let (parent, armed_at) = waiting_on_an_ended_child(&f);
    wake(&f, &parent, armed_at);
    set_finished_at(&f, &parent, 100);

    assert_eq!(spend(&f, &parent, armed_at), SpentWakeup::Removed);
    assert_eq!(f.store.get_session_wakeup(&parent.id).unwrap(), None);
    assert_eq!(finished_at(&f, &parent), Some(100), "still running");

    let before = now_timestamp();
    complete(&f, &parent);
    assert_finished_since(&f, &parent, before, "finished when the turn ended");
}

/// The removal is of the arming that was delivered and no other: a woken
/// turn that arms a new wake-up and ends is waiting again, and the removal
/// neither takes the new one nor records a finish.
#[test]
fn a_woken_turn_that_arms_another_wake_up_is_waiting_again() {
    let f = fixture();
    let (parent, armed_at) = waiting_on_an_ended_child(&f);
    wake(&f, &parent, armed_at);

    let next = child_session(&f, &parent);
    let rearmed = SessionWakeup {
        session_id: parent.id.clone(),
        mode: WakeupMode::All,
        targets: vec![WakeupTarget {
            session_id: next.id.clone(),
            artifact_kind: WakeupArtifactKind::Note,
            artifact_id: "note-2".into(),
        }],
        check_in_at: None,
        created_at: armed_at + 1,
    };
    assert!(
        f.store
            .arm_session_wakeup_unless(&rearmed, |_| Ok(false))
            .unwrap()
            .armed
    );
    complete(&f, &parent);
    assert_eq!(finished_at(&f, &parent), None);

    assert_eq!(spend(&f, &parent, armed_at), SpentWakeup::NotArmed);

    assert_eq!(
        f.store.get_session_wakeup(&parent.id).unwrap(),
        Some(rearmed)
    );
    assert_eq!(finished_at(&f, &parent), None);
    assert_eq!(activity(&f.store), BTreeMap::new());
}

/// A woken turn that fails is recorded by its failure, wake-up or not, and
/// the removal that follows takes the wake-up without recording it again.
#[test]
fn a_woken_turn_that_fails_is_recorded_by_the_failure_and_not_the_removal() {
    let f = fixture();
    let (parent, armed_at) = waiting_on_an_ended_child(&f);
    wake(&f, &parent, armed_at);

    let before = now_timestamp();
    end(&f, &parent, SessionStatus::Error, CompletionReason::Crashed);
    assert_finished_since(&f, &parent, before, "the failure");
    set_finished_at(&f, &parent, 100);
    set_updated_at(&f, &parent, 5_000);

    assert_eq!(spend(&f, &parent, armed_at), SpentWakeup::Removed);
    assert_eq!(f.store.get_session_wakeup(&parent.id).unwrap(), None);
    assert_eq!(finished_at(&f, &parent), Some(100));
}

/// A woken turn the user stops has its wake-up removed by the runner when
/// the run ends, which records nothing. The delivery's removal then finds
/// nothing, and records nothing: a stop is not a finish, whether the turn
/// was recorded `cancelled` or, for a Stop that landed late, `completed`.
#[test]
fn a_woken_turn_the_user_stops_is_not_recorded_by_the_removal() {
    for (status, reason) in [
        (SessionStatus::Cancelled, CompletionReason::Interrupted),
        (SessionStatus::Completed, CompletionReason::TurnComplete),
    ] {
        let f = fixture();
        let (parent, armed_at) = waiting_on_an_ended_child(&f);
        wake(&f, &parent, armed_at);

        end(&f, &parent, status.clone(), reason);
        assert!(f
            .store
            .delete_session_wakeup_armed_at(&parent.id, armed_at)
            .unwrap());

        assert_eq!(
            spend(&f, &parent, armed_at),
            SpentWakeup::NotArmed,
            "{status:?}"
        );
        assert_eq!(finished_at(&f, &parent), None, "{status:?}");
    }
}

/// An app quit that ends the session between the claim and the removal
/// leaves the wake-up armed: the quit may have landed before the turn
/// began, with the wake-up's message never sent. Whoever restarts the
/// session, the wake-up is delivered after that turn, and the turn it then
/// starts is the one recorded as the finish.
#[test]
fn a_wake_up_is_left_armed_for_a_session_an_app_quit_ended() {
    for status in [SessionStatus::Cancelled, SessionStatus::Error] {
        let f = fixture();
        let (parent, armed_at) = waiting_on_an_ended_child(&f);
        wake(&f, &parent, armed_at);
        end(&f, &parent, status.clone(), CompletionReason::AppQuit);

        let raises = f.store.session_status_signal().raises();
        assert_eq!(
            spend(&f, &parent, armed_at),
            SpentWakeup::LeftForQuit,
            "{status:?}"
        );
        assert_eq!(f.store.session_status_signal().raises(), raises);
        let armed = f.store.get_session_wakeup(&parent.id).unwrap();
        assert_eq!(armed.map(|wakeup| wakeup.created_at), Some(armed_at));
        assert_eq!(finished_at(&f, &parent), None, "{status:?}");

        // The session is restarted, and that turn ends: still waiting on a
        // wake-up that has yet to be delivered.
        assert!(f.store.transition_to_running(&parent.id).unwrap());
        complete(&f, &parent);
        assert_eq!(finished_at(&f, &parent), None, "{status:?}");

        // It is delivered again, and this time the turn starts and ends.
        wake(&f, &parent, armed_at);
        assert_eq!(spend(&f, &parent, armed_at), SpentWakeup::Removed);
        let before = now_timestamp();
        complete(&f, &parent);
        assert_finished_since(&f, &parent, before, "finished after the second delivery");
    }
}

/// One claim a delivery makes is not the wake-up's own: a landed independent
/// commit session is claimed to start its implementation over
/// (`Store::claim_independent_session_restart`). It leaves the wake-up
/// armed too, and the same removal records a turn that ended first.
#[test]
fn a_restarted_independent_session_woken_by_a_delivery_is_recorded_the_same_way() {
    let f = fixture();
    let session = branch_session(&f);
    let target = branch_session(&f);
    arm_wakeup(&f, &session, &target);
    complete(&f, &session);
    assert_eq!(finished_at(&f, &session), None, "waiting");
    let armed_at = f
        .store
        .get_session_wakeup(&session.id)
        .unwrap()
        .expect("armed")
        .created_at;
    // Landed: at rest in the integrated phase.
    let rows = f
        .store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE sessions SET independent_phase = ?1 WHERE id = ?2",
            params![IndependentPhase::Integrated.as_str(), session.id],
        )
        .unwrap();
    assert_eq!(rows, 1);

    assert!(f
        .store
        .claim_independent_session_restart(&session.id)
        .unwrap());
    assert!(f.store.get_session_wakeup(&session.id).unwrap().is_some());
    complete(&f, &session);
    assert_eq!(finished_at(&f, &session), None, "read as a wait");
    set_updated_at(&f, &session, 5_000);

    assert_eq!(spend(&f, &session, armed_at), SpentWakeup::Removed);
    assert_eq!(finished_at(&f, &session), Some(5_000));
    assert_eq!(
        activity(&f.store),
        BTreeMap::from([(f.project.id.clone(), 5_000)])
    );
}

/// A turn the user started in a waiting session (a follow-up message) is
/// not the turn the wake-up is for. It ends with the wake-up still armed,
/// and the session is still waiting.
#[test]
fn a_follow_up_turn_in_a_waiting_session_leaves_it_waiting() {
    let f = fixture();
    let (parent, _) = waiting_on_an_ended_child(&f);

    assert!(f.store.transition_to_running(&parent.id).unwrap());
    complete(&f, &parent);

    assert!(f.store.get_session_wakeup(&parent.id).unwrap().is_some());
    assert_eq!(finished_at(&f, &parent), None);
}

/// The wake-up service gives up on a wake-up when nothing will ever wake
/// its session. The turn that armed it was the session's last, and no
/// status write follows to say so: the removal records the finish.
#[test]
fn a_wake_up_the_service_gives_up_on_finishes_the_session() {
    let f = fixture();
    let (parent, armed_at) = waiting_on_an_ended_child(&f);
    assert_eq!(activity(&f.store), BTreeMap::new());

    let before = now_timestamp();
    let raises = f.store.session_status_signal().raises();
    assert!(f
        .store
        .give_up_session_wakeup_armed_at(&parent.id, armed_at)
        .unwrap());

    assert_eq!(f.store.get_session_wakeup(&parent.id).unwrap(), None);
    assert!(f.store.session_status_signal().raises() > raises);
    let at = finished_at(&f, &parent).expect("finished");
    assert!(at >= before, "at the removal, not at the turn's end");
    assert_eq!(
        activity(&f.store),
        BTreeMap::from([(f.project.id.clone(), at)])
    );

    // Once: there is nothing left to give up on.
    set_finished_at(&f, &parent, 100);
    assert!(!f
        .store
        .give_up_session_wakeup_armed_at(&parent.id, armed_at)
        .unwrap());
    assert_eq!(finished_at(&f, &parent), Some(100));
}

/// Giving up on an arming the session has replaced removes nothing and
/// records nothing: the session is waiting on the new one.
#[test]
fn giving_up_on_a_replaced_wake_up_changes_nothing() {
    let f = fixture();
    let (parent, armed_at) = waiting_on_an_ended_child(&f);

    assert!(!f
        .store
        .give_up_session_wakeup_armed_at(&parent.id, armed_at - 1)
        .unwrap());

    assert!(f.store.get_session_wakeup(&parent.id).unwrap().is_some());
    assert_eq!(finished_at(&f, &parent), None);
}

/// Only a session left `completed` is given a finish by the removal. A
/// stopped one is not finished, a failed one was stamped when it failed,
/// and one that is running will be when its turn ends.
#[test]
fn giving_up_records_a_finish_only_for_a_session_that_ended_its_turn() {
    for status in [
        SessionStatus::Running,
        SessionStatus::Cancelled,
        SessionStatus::Error,
    ] {
        let f = fixture();
        let parent = project_session(&f);
        let child = child_session(&f, &parent);
        arm_wakeup(&f, &parent, &child);
        let reason = match status {
            SessionStatus::Cancelled => Some(CompletionReason::Interrupted),
            SessionStatus::Error => Some(CompletionReason::Crashed),
            _ => None,
        };
        if let Some(reason) = reason {
            end(&f, &parent, status.clone(), reason);
        }
        let as_it_was = finished_at(&f, &parent);
        assert_eq!(
            as_it_was.is_some(),
            status == SessionStatus::Error,
            "{status:?}"
        );
        let armed_at = f
            .store
            .get_session_wakeup(&parent.id)
            .unwrap()
            .unwrap()
            .created_at;

        assert!(f
            .store
            .give_up_session_wakeup_armed_at(&parent.id, armed_at)
            .unwrap());

        assert_eq!(finished_at(&f, &parent), as_it_was, "{status:?}");
    }
}

/// The removals that are the user's doing record nothing: "Stop waiting",
/// and the removal made for a run the user stopped.
#[test]
fn a_wake_up_the_user_calls_off_does_not_finish_the_session() {
    let f = fixture();
    let (parent, _) = waiting_on_an_ended_child(&f);
    assert!(f.store.delete_session_wakeup(&parent.id).unwrap());
    assert_eq!(finished_at(&f, &parent), None, "Stop waiting");

    let f = fixture();
    let (parent, armed_at) = waiting_on_an_ended_child(&f);
    assert!(f
        .store
        .delete_session_wakeup_armed_at(&parent.id, armed_at)
        .unwrap());
    assert_eq!(finished_at(&f, &parent), None, "a stopped run");
    assert_eq!(activity(&f.store), BTreeMap::new());
}
