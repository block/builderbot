//! When a session counts as finished (`sessions.finished_at`, migration
//! 0060): the rule itself, held to one table, and what a wake-up going away
//! does to it.
//!
//! The reads built on the column are tested beside them
//! (`project_activity`), whose fixture this uses.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::Connection;

use super::migration_tests::{cleanup_db, temp_db_path};
use super::models::{Branch, CompletionReason, Project, ProjectNote, Session, SessionStatus};
use super::project_activity::tests::{
    activity, arm_wakeup, assert_finished_since, branch_session, child_session, complete, end,
    finished_at, fixture, project_session, set_finished_at, Fixture,
};
use super::{now_timestamp, SessionWakeup, Store, WakeupArtifactKind, WakeupMode, WakeupTarget};
use crate::session_wakeups::evaluate::{waiting_session_state, WaitingSession};

// =============================================================================
// The rule, for every status and reason
// =============================================================================

/// Whether a session whose row reads `status` and `reason` is finished,
/// before its wake-up is asked about: the table migration 0060's SQL is
/// held to.
///
/// Every variant is named and there is no catch-all, on purpose. A new
/// status, or a new reason a session can be `error` for, does not compile
/// here until someone has decided whether it is a real end. `detached` and
/// `app_quit` are the two failures that are not: a claim that settles later,
/// and a quit that launch resume offers to undo. Deciding "not finished"
/// for a new one takes a migration that recreates
/// `trg_stamp_session_finished_at`, which is what the tests below then ask
/// for by failing.
fn ends_the_session(status: &SessionStatus, reason: Option<&CompletionReason>) -> bool {
    match status {
        SessionStatus::Queued
        | SessionStatus::Running
        | SessionStatus::Disconnected
        | SessionStatus::Paused
        | SessionStatus::Cancelled => false,
        // Whatever the reason: `hold_stopped` and `held_until_cap` are how
        // a turn with background work ends, and a Stop that lands late
        // leaves `turn_complete`.
        SessionStatus::Completed => true,
        SessionStatus::Error => match reason {
            Some(CompletionReason::Detached | CompletionReason::AppQuit) => false,
            Some(
                CompletionReason::TurnComplete
                | CompletionReason::HeldUntilCap
                | CompletionReason::HoldStopped
                | CompletionReason::Interrupted
                | CompletionReason::ProjectSessionInterrupted
                | CompletionReason::Crashed
                | CompletionReason::RemoteAgentLost
                | CompletionReason::RateLimited
                | CompletionReason::Unknown,
            )
            | None => true,
        },
    }
}

/// [`ends_the_session`], with the one thing the row does not say: a
/// `completed` session with a wake-up armed is waiting, not finished. A
/// failure is an end whatever the session was waiting on.
fn finished(status: &SessionStatus, reason: Option<&CompletionReason>, waiting: bool) -> bool {
    ends_the_session(status, reason) && !(waiting && *status == SessionStatus::Completed)
}

fn statuses() -> Vec<SessionStatus> {
    vec![
        SessionStatus::Queued,
        SessionStatus::Running,
        SessionStatus::Disconnected,
        SessionStatus::Paused,
        SessionStatus::Completed,
        SessionStatus::Error,
        SessionStatus::Cancelled,
    ]
}

fn reasons() -> Vec<CompletionReason> {
    vec![
        CompletionReason::TurnComplete,
        CompletionReason::HeldUntilCap,
        CompletionReason::HoldStopped,
        CompletionReason::Interrupted,
        CompletionReason::ProjectSessionInterrupted,
        CompletionReason::Crashed,
        CompletionReason::RemoteAgentLost,
        CompletionReason::RateLimited,
        CompletionReason::AppQuit,
        CompletionReason::Detached,
        CompletionReason::Unknown,
    ]
}

/// Where `status` is in [`statuses`]. No catch-all: a new variant does not
/// compile until it has a place here, and the place has to be in the list
/// too (`the_walk_covers_every_status_and_reason`).
fn place_of_status(status: &SessionStatus) -> usize {
    match status {
        SessionStatus::Queued => 0,
        SessionStatus::Running => 1,
        SessionStatus::Disconnected => 2,
        SessionStatus::Paused => 3,
        SessionStatus::Completed => 4,
        SessionStatus::Error => 5,
        SessionStatus::Cancelled => 6,
    }
}

/// [`place_of_status`] for [`reasons`].
fn place_of_reason(reason: &CompletionReason) -> usize {
    match reason {
        CompletionReason::TurnComplete => 0,
        CompletionReason::HeldUntilCap => 1,
        CompletionReason::HoldStopped => 2,
        CompletionReason::Interrupted => 3,
        CompletionReason::ProjectSessionInterrupted => 4,
        CompletionReason::Crashed => 5,
        CompletionReason::RemoteAgentLost => 6,
        CompletionReason::RateLimited => 7,
        CompletionReason::AppQuit => 8,
        CompletionReason::Detached => 9,
        CompletionReason::Unknown => 10,
    }
}

/// One state a session row can be in, as the rule sees it.
#[derive(Debug, Clone)]
struct State {
    status: SessionStatus,
    reason: Option<CompletionReason>,
    /// Whether a wake-up is armed for the session.
    waiting: bool,
}

impl State {
    fn finished(&self) -> bool {
        finished(&self.status, self.reason.as_ref(), self.waiting)
    }

    fn name(&self) -> String {
        format!(
            "{}/{}{}",
            self.status.as_str(),
            self.reason.as_ref().map_or("no reason", |r| r.as_str()),
            if self.waiting { ", waiting" } else { "" }
        )
    }
}

/// Every status with every reason and with none, each with and without a
/// wake-up armed. Most of these no writer produces (a `queued` row has no
/// reason); the SQL is asked about all of them, since it would answer.
fn every_state() -> Vec<State> {
    let mut states = Vec::new();
    for status in statuses() {
        for reason in std::iter::once(None).chain(reasons().into_iter().map(Some)) {
            for waiting in [false, true] {
                states.push(State {
                    status: status.clone(),
                    reason: reason.clone(),
                    waiting,
                });
            }
        }
    }
    states
}

/// Write `state` to the session's row through the store's unguarded status
/// writer, which names both columns the trigger watches.
fn write(store: &Store, session: &Session, state: &State) {
    store
        .update_session_status(
            &session.id,
            state.status.clone(),
            Some("why"),
            state.reason.as_ref(),
        )
        .unwrap();
}

#[test]
fn the_walk_covers_every_status_and_reason() {
    // The lists are in the order of the exhaustive matches, with nothing
    // left out or said twice. A variant added to an enum fails to compile
    // in `place_of_*`; given a place there and not in the list, it fails
    // here.
    let statuses = statuses();
    for (place, status) in statuses.iter().enumerate() {
        assert_eq!(place_of_status(status), place, "{status:?}");
    }
    assert_eq!(
        place_of_status(statuses.last().unwrap()),
        statuses.len() - 1
    );
    assert_eq!(statuses.len(), 7, "a new status belongs in `statuses`");

    let reasons = reasons();
    for (place, reason) in reasons.iter().enumerate() {
        assert_eq!(place_of_reason(reason), place, "{reason:?}");
    }
    assert_eq!(reasons.len(), 11, "a new reason belongs in `reasons`");

    assert_eq!(every_state().len(), 7 * 12 * 2);
}

/// The trigger's test of the row a status write leaves: from `running`,
/// which is not finished, a write stamps the session exactly when the state
/// it writes is finished.
#[test]
fn finished_rule_is_decided_for_every_status_and_reason() {
    let f = fixture();
    let target = branch_session(&f);
    for state in every_state() {
        let session = branch_session(&f);
        if state.waiting {
            arm_wakeup(&f, &session, &target);
        }

        write(&f.store, &session, &state);

        let written_at = f
            .store
            .get_session(&session.id)
            .unwrap()
            .unwrap()
            .updated_at;
        let expected = state.finished().then_some(written_at);
        assert_eq!(finished_at(&f, &session), expected, "{}", state.name());
    }
}

/// The trigger's test of the row a status write finds: a write that leaves
/// the session finished moves the time exactly when the state it found was
/// not finished.
#[test]
fn a_finish_is_stamped_only_from_a_state_that_is_not_finished() {
    let f = fixture();
    let target = branch_session(&f);
    let failure = State {
        status: SessionStatus::Error,
        reason: Some(CompletionReason::Crashed),
        waiting: false,
    };
    assert!(failure.finished());
    for state in every_state() {
        let session = branch_session(&f);
        if state.waiting {
            arm_wakeup(&f, &session, &target);
        }
        write(&f.store, &session, &state);
        set_finished_at(&f, &session, 100);

        // A failure is finished with or without the wake-up.
        write(&f.store, &session, &failure);

        let moved = finished_at(&f, &session) != Some(100);
        assert_eq!(moved, !state.finished(), "{}", state.name());
    }
}

/// The backfill's two statements of the rule: a store from the build before
/// the migration, holding one branch session and one project session in
/// every state, each the only session of its branch or project. Opening it
/// gives a finish time to exactly the finished ones.
#[test]
fn the_backfill_decides_every_status_and_reason_as_the_trigger_does() {
    let path = temp_db_path("session-finished-every-state");
    let store = Store::new(&path).unwrap();
    let states = every_state();
    let mut branch_sessions = Vec::new();
    let mut project_sessions = Vec::new();
    for (n, state) in states.iter().enumerate() {
        let project = Project::new(&format!("test-owner/repo-{n}"));
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();

        let on_branch = Session::new_running("work", Path::new("/tmp")).with_branch(&branch.id);
        store.create_session(&on_branch).unwrap();
        // In a project of its own, so that the branch session is the only
        // one of its group and this one the only one of its own.
        let planning = Project::new(&format!("test-owner/planning-{n}"));
        store.create_project(&planning).unwrap();
        let of_project = Session::new_running("plan", Path::new("/tmp"));
        store.create_session(&of_project).unwrap();
        store
            .create_project_note(
                &ProjectNote::new(&planning.id, "", "").with_session(&of_project.id),
            )
            .unwrap();

        for session in [&on_branch, &of_project] {
            if state.waiting {
                store
                    .arm_session_wakeup_unless(
                        &SessionWakeup {
                            session_id: session.id.clone(),
                            mode: WakeupMode::All,
                            targets: vec![WakeupTarget {
                                session_id: "a-repo-session".into(),
                                artifact_kind: WakeupArtifactKind::Note,
                                artifact_id: "note-1".into(),
                            }],
                            check_in_at: None,
                            created_at: now_timestamp(),
                        },
                        |_| Ok(false),
                    )
                    .unwrap();
            }
            write(&store, session, state);
        }
        branch_sessions.push(on_branch);
        project_sessions.push(of_project);
    }
    drop(store);

    // Put the file back to what the previous build left: schema 59 and no
    // finish times.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TRIGGER trg_stamp_session_finished_at;
         DROP INDEX idx_sessions_finished;
         ALTER TABLE sessions DROP COLUMN finished_at;
         PRAGMA user_version = 59;",
    )
    .unwrap();
    drop(conn);

    let store = Store::new(&path).unwrap();
    for (n, state) in states.iter().enumerate() {
        for (source, session) in [
            ("branch", &branch_sessions[n]),
            ("project", &project_sessions[n]),
        ] {
            let written_at = store.get_session(&session.id).unwrap().unwrap().updated_at;
            assert_eq!(
                store.session_finished_at(&session.id),
                state.finished().then_some(written_at),
                "{source} session, {}",
                state.name()
            );
        }
    }
    drop(store);
    cleanup_db(&path);
}

/// The wake-up service reads a failed session's row with a rule of its own
/// (`waiting_session_state`): a failure it takes the wake-up away for is one
/// that is recorded as a finish, and one it waits out (`detached`,
/// `app_quit`) is not. The two are stated apart, in SQL and in Rust, and
/// have to move together.
#[test]
fn a_failure_is_a_finish_exactly_when_the_wake_up_service_reads_it_as_one() {
    for reason in std::iter::once(None).chain(reasons().into_iter().map(Some)) {
        let mut row = Session::new_running("work", Path::new("/tmp"));
        row.status = SessionStatus::Error;
        row.completion_reason = reason.clone();

        assert_eq!(
            waiting_session_state(&row) == WaitingSession::Stopped,
            ends_the_session(&SessionStatus::Error, reason.as_ref()),
            "{reason:?}"
        );
    }
}

// =============================================================================
// A wake-up going away
// =============================================================================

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

/// A delivery claims the session, launches its resume, and only then makes
/// its own removal of the wake-up, as background store work that can wait a
/// long time on a loaded machine. The woken turn can end first. It used to
/// end with the wake-up it was woken by still armed, so it read as a turn
/// that ends waiting and was never recorded as finished.
#[test]
fn a_woken_turn_that_ends_before_the_delivery_removes_the_wake_up_counts() {
    let f = fixture();
    let (parent, armed_at) = waiting_on_an_ended_child(&f);

    assert!(f
        .store
        .transition_to_running_for_wakeup(&parent.id, None, armed_at, |_| true)
        .unwrap());

    // The turn it was woken for ends, with nothing left to wait on, before
    // the delivery has made its removal.
    let before = now_timestamp();
    complete(&f, &parent);
    assert_finished_since(&f, &parent, before, "finished before the removal");

    // The removal, when it runs, finds nothing and changes nothing.
    let stamped = finished_at(&f, &parent);
    assert!(!f
        .store
        .delete_session_wakeup_armed_at(&parent.id, armed_at)
        .unwrap());
    assert_eq!(finished_at(&f, &parent), stamped);
}

/// The claim spends the wake-up it was made for and no other: a turn that
/// arms a new one and ends is waiting again.
#[test]
fn a_woken_turn_that_arms_another_wake_up_is_waiting_again() {
    let f = fixture();
    let (parent, armed_at) = waiting_on_an_ended_child(&f);
    assert!(f
        .store
        .transition_to_running_for_wakeup(&parent.id, None, armed_at, |_| true)
        .unwrap());

    let next = child_session(&f, &parent);
    arm_wakeup(&f, &parent, &next);
    complete(&f, &parent);

    assert_eq!(finished_at(&f, &parent), None);
    assert_eq!(activity(&f.store), BTreeMap::new());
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
