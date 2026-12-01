//! Arming and clearing through the service's API, as the MCP tool does.

use super::super::arm::{arm, clear, ArmOutcome, WakeupRequest, MAX_TARGETS};
use super::super::evaluate::{
    DEFAULT_CHECK_IN_MINUTES, MAX_CHECK_IN_MINUTES, MIN_CHECK_IN_MINUTES,
};
use super::{end, fixture, Fixture};
use crate::launch_resume::AnswerGate;
use crate::project_mcp::wakeup_target::handle_for_target;
use crate::store::{
    CompletionReason, Session, SessionStatus, WakeupArtifactKind, WakeupMode, WakeupTarget,
};

const NOW: i64 = 1_700_000_000_000;
const MINUTE: i64 = 60_000;

fn request(f: &Fixture, mode: WakeupMode, targets: &[&WakeupTarget]) -> WakeupRequest {
    WakeupRequest {
        session_id: f.parent.id.clone(),
        mode,
        targets: targets.iter().map(|target| (*target).clone()).collect(),
        check_in_after_minutes: None,
    }
}

fn answered() -> AnswerGate {
    AnswerGate::all_answered()
}

#[test]
fn arming_stores_the_request_and_reports_each_session() {
    let f = fixture();
    let (done, done_target) = f.note_child();
    let (_busy, busy_target) = f.child(WakeupArtifactKind::Commit);
    f.complete(&done.id);

    let outcome = arm(
        &f.store,
        &answered(),
        request(&f, WakeupMode::All, &[&done_target, &busy_target]),
        NOW,
    )
    .unwrap();

    let ArmOutcome::Armed { wakeup, sessions } = outcome else {
        panic!("expected an armed wake-up, got {outcome:?}");
    };
    assert_eq!(wakeup.session_id, f.parent.id);
    assert_eq!(wakeup.mode, WakeupMode::All);
    assert_eq!(wakeup.targets, vec![done_target, busy_target]);
    assert_eq!(wakeup.created_at, NOW);
    assert_eq!(
        wakeup.check_in_at,
        Some(NOW + i64::from(DEFAULT_CHECK_IN_MINUTES) * MINUTE)
    );
    assert_eq!(f.armed(), Some(wakeup));
    // What the tool reports back: which have ended already, which it waits
    // on.
    let states: Vec<_> = sessions
        .iter()
        .map(|summary| (summary.state, summary.ended))
        .collect();
    assert_eq!(states, vec![("completed", true), ("running", false)]);
}

#[test]
fn the_check_in_is_held_to_its_range() {
    let f = fixture();
    let (_child, target) = f.note_child();
    let check_in_for = |minutes: Option<u32>| {
        let mut request = request(&f, WakeupMode::All, &[&target]);
        request.check_in_after_minutes = minutes;
        match arm(&f.store, &answered(), request, NOW).unwrap() {
            ArmOutcome::Armed { wakeup, .. } => wakeup.check_in_at.unwrap() - NOW,
            other => panic!("expected an armed wake-up, got {other:?}"),
        }
    };

    assert_eq!(check_in_for(Some(45)), 45 * MINUTE);
    assert_eq!(
        check_in_for(Some(1)),
        i64::from(MIN_CHECK_IN_MINUTES) * MINUTE
    );
    assert_eq!(
        check_in_for(Some(100_000)),
        i64::from(MAX_CHECK_IN_MINUTES) * MINUTE
    );
}

#[test]
fn a_condition_that_already_holds_is_answered_without_arming() {
    let f = fixture();
    let (first, first_target) = f.note_child();
    let (second, second_target) = f.note_child();
    let (_third, third_target) = f.note_child();
    // An earlier wake-up the new request replaces.
    f.arm(WakeupMode::All, &[&third_target]);

    f.complete(&first.id);
    end(
        &f.store,
        &second.id,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    let outcome = arm(
        &f.store,
        &answered(),
        request(&f, WakeupMode::All, &[&first_target, &second_target]),
        NOW,
    )
    .unwrap();

    let ArmOutcome::AlreadySatisfied { sessions } = outcome else {
        panic!("expected the condition to hold already, got {outcome:?}");
    };
    let states: Vec<_> = sessions.iter().map(|summary| summary.state).collect();
    assert_eq!(states, vec!["completed", "cancelled"]);
    assert!(sessions.iter().all(|summary| summary.ended));
    // No turn will be started for this request, and none for the one it
    // replaced.
    assert_eq!(f.armed(), None);

    // `any` holds as soon as one has ended.
    let outcome = arm(
        &f.store,
        &answered(),
        request(&f, WakeupMode::Any, &[&third_target, &first_target]),
        NOW,
    )
    .unwrap();
    assert!(matches!(outcome, ArmOutcome::AlreadySatisfied { .. }));
}

/// A session the quit ended, whose launch offer is open, has not ended: the
/// request is armed, not answered.
#[test]
fn a_quit_ended_target_awaiting_its_offer_is_waited_on() {
    let f = fixture();
    let (child, target) = f.note_child();
    end(
        &f.store,
        &child.id,
        SessionStatus::Cancelled,
        CompletionReason::AppQuit,
    );
    let unanswered = AnswerGate::new(0, []);

    let outcome = arm(
        &f.store,
        &unanswered,
        request(&f, WakeupMode::All, &[&target]),
        NOW,
    )
    .unwrap();
    let ArmOutcome::Armed { sessions, .. } = outcome else {
        panic!("expected an armed wake-up, got {outcome:?}");
    };
    assert!(sessions[0].awaiting_relaunch_answer);
    assert!(!sessions[0].ended);
}

#[test]
fn a_session_can_only_wait_on_sessions_it_started() {
    let f = fixture();
    let (_mine, mine) = f.note_child();
    f.arm(WakeupMode::All, &[&mine]);
    let earlier = f.armed();

    // Started by another project session, and started by the user.
    let other = Session::new_running("Another project", std::path::Path::new("/tmp"));
    f.store.create_session(&other).unwrap();
    let (_theirs, their_target) = f.child_of(&other.id, WakeupArtifactKind::Note);
    let users =
        Session::new_running("By hand", std::path::Path::new("/tmp")).with_branch(&f.branch.id);
    f.store.create_session(&users).unwrap();
    let users_target = WakeupTarget {
        session_id: users.id.clone(),
        artifact_kind: WakeupArtifactKind::Commit,
        artifact_id: "commit".to_string(),
    };
    // The session itself is not its own child either.
    let own_target = WakeupTarget {
        session_id: f.parent.id.clone(),
        artifact_kind: WakeupArtifactKind::Note,
        artifact_id: "note".to_string(),
    };

    for target in [&their_target, &users_target, &own_target] {
        let error = arm(
            &f.store,
            &answered(),
            request(&f, WakeupMode::Any, &[&mine, target]),
            NOW,
        )
        .unwrap_err();
        // Named by its handle, which is all the caller knows it by.
        let handle = handle_for_target(target).unwrap();
        assert!(
            error.contains(&handle) && error.contains("was not started by this session"),
            "{error}"
        );
        // Refused whole: the earlier wake-up is as it was.
        assert_eq!(f.armed(), earlier);
    }
}

#[test]
fn a_target_that_no_longer_exists_counts_as_ended() {
    let f = fixture();
    let (gone, gone_target) = f.note_child();
    let (_busy, busy_target) = f.note_child();
    f.store.delete_session(&gone.id).unwrap();

    let outcome = arm(
        &f.store,
        &answered(),
        request(&f, WakeupMode::All, &[&gone_target, &busy_target]),
        NOW,
    )
    .unwrap();
    let ArmOutcome::Armed { sessions, .. } = outcome else {
        panic!("expected an armed wake-up, got {outcome:?}");
    };
    assert_eq!(sessions[0].state, "deleted");
    assert!(sessions[0].ended);

    let outcome = arm(
        &f.store,
        &answered(),
        request(&f, WakeupMode::All, &[&gone_target]),
        NOW,
    )
    .unwrap();
    assert!(matches!(outcome, ArmOutcome::AlreadySatisfied { .. }));
}

#[test]
fn a_session_named_twice_is_waited_on_once_and_the_list_is_bounded() {
    let f = fixture();
    let (_child, target) = f.note_child();

    let outcome = arm(
        &f.store,
        &answered(),
        request(&f, WakeupMode::All, &[&target, &target]),
        NOW,
    )
    .unwrap();
    let ArmOutcome::Armed { wakeup, sessions } = outcome else {
        panic!("expected an armed wake-up, got {outcome:?}");
    };
    assert_eq!(wakeup.targets, vec![target.clone()]);
    assert_eq!(sessions.len(), 1);

    let too_many: Vec<WakeupTarget> = (0..=MAX_TARGETS)
        .map(|i| WakeupTarget {
            session_id: format!("session-{i}"),
            artifact_kind: WakeupArtifactKind::Note,
            artifact_id: format!("note-{i}"),
        })
        .collect();
    let error = arm(
        &f.store,
        &answered(),
        WakeupRequest {
            session_id: f.parent.id.clone(),
            mode: WakeupMode::All,
            targets: too_many,
            check_in_after_minutes: None,
        },
        NOW,
    )
    .unwrap_err();
    assert!(error.contains("at most 32 sessions"), "{error}");
    // The earlier wake-up stands.
    assert_eq!(f.armed(), Some(wakeup));
}

#[test]
fn an_empty_request_and_clear_stop_the_waiting() {
    let f = fixture();
    let (_child, target) = f.note_child();

    f.arm(WakeupMode::All, &[&target]);
    let outcome = arm(
        &f.store,
        &answered(),
        request(&f, WakeupMode::All, &[]),
        NOW,
    )
    .unwrap();
    assert_eq!(outcome, ArmOutcome::Cleared { was_armed: true });
    assert_eq!(f.armed(), None);
    let outcome = arm(
        &f.store,
        &answered(),
        request(&f, WakeupMode::All, &[]),
        NOW,
    )
    .unwrap();
    assert_eq!(outcome, ArmOutcome::Cleared { was_armed: false });

    f.arm(WakeupMode::All, &[&target]);
    assert!(clear(&f.store, &f.parent.id).unwrap());
    assert!(!clear(&f.store, &f.parent.id).unwrap());
    assert_eq!(f.armed(), None);
}

#[test]
fn a_session_that_does_not_exist_cannot_arm() {
    let f = fixture();
    let (_child, target) = f.note_child();
    let mut request = request(&f, WakeupMode::All, &[&target]);
    request.session_id = "gone".to_string();
    let error = arm(&f.store, &answered(), request, NOW).unwrap_err();
    assert!(error.contains("Session not found"), "{error}");
}
