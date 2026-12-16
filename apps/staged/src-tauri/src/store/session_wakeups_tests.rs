//! Armed wake-ups: arming, replacing, clearing, and the two reads the
//! service depends on.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::params;

use super::id_lists::IDS_PER_STATEMENT;
use super::models::*;
use super::{
    SessionWakeup, Store, StoreError, WakeupArtifactKind, WakeupMode, WakeupSnapshot, WakeupTarget,
};

// =============================================================================
// Helpers
// =============================================================================

fn running_session(store: &Store, prompt: &str) -> Session {
    let session = Session::new_running(prompt, Path::new("/tmp")).with_agent("acp-1");
    store.create_session(&session).unwrap();
    session
}

fn complete(store: &Store, session_id: &str) {
    assert!(store
        .transition_from_running(
            session_id,
            SessionStatus::Completed,
            None,
            Some(&CompletionReason::TurnComplete),
        )
        .unwrap());
}

fn target(session: &Session) -> WakeupTarget {
    WakeupTarget {
        session_id: session.id.clone(),
        artifact_kind: WakeupArtifactKind::Note,
        artifact_id: format!("note-{}", session.id),
    }
}

fn wakeup(waiting: &Session, targets: &[&Session], created_at: i64) -> SessionWakeup {
    SessionWakeup {
        session_id: waiting.id.clone(),
        mode: WakeupMode::All,
        targets: targets.iter().map(|session| target(session)).collect(),
        check_in_at: Some(created_at + 60_000),
        created_at,
    }
}

/// Arm `wakeup` as a caller whose condition does not hold yet.
fn arm(store: &Store, wakeup: &SessionWakeup) {
    assert!(
        store
            .arm_session_wakeup_unless(wakeup, |_| Ok(false))
            .unwrap()
            .armed
    );
}

fn every_target_completed(targets: &[Option<Session>]) -> Result<bool, StoreError> {
    Ok(targets.iter().all(|target| {
        target
            .as_ref()
            .map_or(true, |session| session.status == SessionStatus::Completed)
    }))
}

// =============================================================================
// Arming
// =============================================================================

#[test]
fn an_armed_wakeup_reads_back_as_it_was_written() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let first = running_session(&store, "one");
    let second = running_session(&store, "two");

    let mut armed = wakeup(&waiting, &[&first, &second], 1_000);
    armed.mode = WakeupMode::Any;
    armed.targets[1].artifact_kind = WakeupArtifactKind::Review;
    let arming = store
        .arm_session_wakeup_unless(&armed, |targets| {
            // The targets arrive in the wake-up's order, as the rows are.
            let ids: Vec<_> = targets
                .iter()
                .map(|target| target.as_ref().map(|session| session.id.clone()))
                .collect();
            assert_eq!(ids, vec![Some(first.id.clone()), Some(second.id.clone())]);
            Ok(false)
        })
        .unwrap();
    assert!(arming.armed);
    assert_eq!(arming.targets.len(), 2);

    assert_eq!(
        store.get_session_wakeup(&waiting.id).unwrap(),
        Some(armed.clone())
    );
    assert_eq!(store.list_session_wakeups().unwrap(), vec![armed]);
    assert_eq!(store.get_session_wakeup(&first.id).unwrap(), None);
}

#[test]
fn arming_again_replaces_the_session_s_wakeup() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let first = running_session(&store, "one");
    let second = running_session(&store, "two");

    arm(&store, &wakeup(&waiting, &[&first], 1_000));
    let mut replacement = wakeup(&waiting, &[&second], 2_000);
    replacement.mode = WakeupMode::Any;
    replacement.check_in_at = None;
    arm(&store, &replacement);

    assert_eq!(store.list_session_wakeups().unwrap(), vec![replacement]);
}

#[test]
fn a_condition_that_already_holds_arms_nothing_and_removes_the_earlier_wakeup() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let first = running_session(&store, "one");
    let second = running_session(&store, "two");
    arm(&store, &wakeup(&waiting, &[&first], 1_000));

    complete(&store, &second.id);
    let arming = store
        .arm_session_wakeup_unless(&wakeup(&waiting, &[&second], 2_000), every_target_completed)
        .unwrap();

    assert!(!arming.armed);
    assert_eq!(
        arming.targets[0]
            .as_ref()
            .map(|session| session.status.clone()),
        Some(SessionStatus::Completed)
    );
    // The caller asked to replace its wake-up and has its answer.
    assert_eq!(store.list_session_wakeups().unwrap(), vec![]);
}

#[test]
fn a_refused_arming_leaves_the_earlier_wakeup_alone() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let first = running_session(&store, "one");
    let second = running_session(&store, "two");
    let earlier = wakeup(&waiting, &[&first], 1_000);
    arm(&store, &earlier);

    let refused = store
        .arm_session_wakeup_unless(&wakeup(&waiting, &[&second], 2_000), |_| {
            Err(StoreError("not yours".to_string()))
        })
        .unwrap_err();
    assert_eq!(refused.0, "not yours");
    assert_eq!(store.list_session_wakeups().unwrap(), vec![earlier.clone()]);

    // The transaction was rolled back and the connection is usable: a later
    // arming goes through.
    arm(&store, &wakeup(&waiting, &[&second], 3_000));
    assert_ne!(store.list_session_wakeups().unwrap(), vec![earlier]);
}

#[test]
fn a_wakeup_needs_targets_and_a_session_that_exists() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let child = running_session(&store, "one");

    let no_targets = wakeup(&waiting, &[], 1_000);
    assert!(store
        .arm_session_wakeup_unless(&no_targets, |_| Ok(false))
        .is_err());

    let mut no_session = wakeup(&waiting, &[&child], 1_000);
    no_session.session_id = "gone".to_string();
    let error = store
        .arm_session_wakeup_unless(&no_session, |_| Ok(false))
        .unwrap_err();
    assert!(error.0.contains("Session not found"), "{}", error.0);
    assert_eq!(store.list_session_wakeups().unwrap(), vec![]);
}

#[test]
fn a_target_that_no_longer_exists_reads_as_none() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let child = running_session(&store, "one");
    let gone = running_session(&store, "two");
    store.delete_session(&gone.id).unwrap();

    let arming = store
        .arm_session_wakeup_unless(&wakeup(&waiting, &[&child, &gone], 1_000), |targets| {
            assert!(targets[0].is_some());
            assert!(targets[1].is_none());
            Ok(false)
        })
        .unwrap();
    assert!(arming.targets[1].is_none());
}

/// The reason arming is one transaction: a target cannot end between the
/// read the condition is judged on and the row being written.
#[test]
fn a_status_write_waits_for_an_arming_in_progress() {
    let store = Arc::new(Store::in_memory().unwrap());
    let waiting = running_session(&store, "project");
    let child = running_session(&store, "one");

    let writer = std::thread::scope(|scope| {
        let mut writer = None;
        let arming = store
            .arm_session_wakeup_unless(&wakeup(&waiting, &[&child], 1_000), |targets| {
                assert_eq!(
                    targets[0].as_ref().map(|session| session.status.clone()),
                    Some(SessionStatus::Running)
                );
                // The child ends while the condition is being judged.
                let handle = scope.spawn(|| complete(&store, &child.id));
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while store.connection_waiters() == 0 {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the status write never reached the write connection"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                // It is waiting, not done: the row the condition read is
                // still the row.
                assert!(!handle.is_finished());
                writer = Some(handle);
                Ok(false)
            })
            .unwrap();
        assert!(arming.armed);
        writer.unwrap().join().unwrap();
    });
    let () = writer;

    // The write landed after the row was armed, so the next read sees both.
    let snapshot = store.session_wakeup_snapshot(&waiting.id).unwrap().unwrap();
    assert_eq!(
        snapshot.targets[0]
            .as_ref()
            .map(|session| session.status.clone()),
        Some(SessionStatus::Completed)
    );
}

// =============================================================================
// Clearing
// =============================================================================

#[test]
fn clearing_removes_the_wakeup_and_says_whether_there_was_one() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let child = running_session(&store, "one");
    arm(&store, &wakeup(&waiting, &[&child], 1_000));

    assert!(store.delete_session_wakeup(&waiting.id).unwrap());
    assert!(!store.delete_session_wakeup(&waiting.id).unwrap());
    assert_eq!(store.list_session_wakeups().unwrap(), vec![]);
}

#[test]
fn a_delete_by_arming_keeps_a_wakeup_armed_since() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let child = running_session(&store, "one");
    arm(&store, &wakeup(&waiting, &[&child], 1_000));
    let rearmed = wakeup(&waiting, &[&child], 2_000);
    arm(&store, &rearmed);

    // The service acted on the first arming; the session has armed again.
    assert!(!store
        .delete_session_wakeup_armed_at(&waiting.id, 1_000)
        .unwrap());
    assert_eq!(store.list_session_wakeups().unwrap(), vec![rearmed]);
    assert!(store
        .delete_session_wakeup_armed_at(&waiting.id, 2_000)
        .unwrap());
    assert_eq!(store.list_session_wakeups().unwrap(), vec![]);
}

/// Foreign keys are enforced on the write connection, so the row goes with
/// its session: no delete path has to remember it.
#[test]
fn deleting_the_waiting_session_removes_its_wakeup() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let other = running_session(&store, "another project");
    let child = running_session(&store, "one");
    arm(&store, &wakeup(&waiting, &[&child], 1_000));
    let kept = wakeup(&other, &[&child], 2_000);
    arm(&store, &kept);

    store.delete_session(&waiting.id).unwrap();

    assert_eq!(store.list_session_wakeups().unwrap(), vec![kept.clone()]);

    // Deleting a target leaves the row: the target reads as gone.
    store.delete_session(&child.id).unwrap();
    assert_eq!(store.list_session_wakeups().unwrap(), vec![kept]);
    let snapshot = store.session_wakeup_snapshot(&other.id).unwrap().unwrap();
    assert_eq!(snapshot.targets.len(), 1);
    assert!(snapshot.targets[0].is_none());
}

// =============================================================================
// Reads
// =============================================================================

#[test]
fn wakeups_list_oldest_first() {
    let store = Store::in_memory().unwrap();
    let child = running_session(&store, "one");
    let later = running_session(&store, "later");
    let earlier = running_session(&store, "earlier");
    arm(&store, &wakeup(&later, &[&child], 2_000));
    arm(&store, &wakeup(&earlier, &[&child], 1_000));

    let order: Vec<_> = store
        .list_session_wakeups()
        .unwrap()
        .into_iter()
        .map(|wakeup| wakeup.session_id)
        .collect();
    assert_eq!(order, vec![earlier.id, later.id]);
}

#[test]
fn a_snapshot_carries_the_session_its_targets_and_its_queue() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let done = running_session(&store, "one");
    let busy = running_session(&store, "two");
    complete(&store, &done.id);
    arm(&store, &wakeup(&waiting, &[&done, &busy], 1_000));

    assert!(store.session_wakeup_snapshot(&done.id).unwrap().is_none());

    let snapshot = store.session_wakeup_snapshot(&waiting.id).unwrap().unwrap();
    assert_eq!(snapshot.wakeup.created_at, 1_000);
    assert_eq!(
        snapshot.session.as_ref().map(|session| session.id.as_str()),
        Some(waiting.id.as_str())
    );
    let statuses: Vec<_> = snapshot
        .targets
        .iter()
        .map(|target| target.as_ref().map(|session| session.status.clone()))
        .collect();
    assert_eq!(
        statuses,
        vec![Some(SessionStatus::Completed), Some(SessionStatus::Running)]
    );
    assert!(!snapshot.has_queued_message);

    // A follow-up the user queued while the session ran, then one that has
    // been claimed and is on its way: both are still to be delivered.
    let queued = store
        .add_queued_session_message(&waiting.id, "and another thing", &[], None)
        .unwrap();
    let snapshot = store.session_wakeup_snapshot(&waiting.id).unwrap().unwrap();
    assert!(snapshot.has_queued_message);
    assert_eq!(snapshot.message_claimed_at, None, "queued, not being sent");
    complete(&store, &waiting.id);
    let claimed = store
        .claim_queued_session_message(&queued.id)
        .unwrap()
        .expect("the follow-up is claimed");
    let snapshot = store.session_wakeup_snapshot(&waiting.id).unwrap().unwrap();
    assert!(snapshot.has_queued_message);
    assert!(claimed.claimed_at.is_some());
    assert_eq!(snapshot.message_claimed_at, claimed.claimed_at);
    // Sent: the turn it started is the session's business from here on.
    let message_id = store
        .add_session_message(&waiting.id, MessageRole::User, "and another thing")
        .unwrap();
    assert!(store
        .mark_queued_session_message_sent(&queued.id, message_id)
        .unwrap());
    let snapshot = store.session_wakeup_snapshot(&waiting.id).unwrap().unwrap();
    assert!(!snapshot.has_queued_message);
    assert_eq!(snapshot.message_claimed_at, None);
    assert_eq!(
        snapshot.session.map(|session| session.status),
        Some(SessionStatus::Completed)
    );
}

/// A row this build cannot read does not take the list down with it: it
/// reads as a wake-up with nothing to wait on, which the service drops.
/// Deferring only ever moves a check-in later: one due sooner is moved to
/// the time given, one due later and one that is not set are left alone.
#[test]
fn a_check_in_is_deferred_only_when_it_is_due_sooner() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let busy = running_session(&store, "one");
    // Checks in at 61 000.
    arm(&store, &wakeup(&waiting, &[&busy], 1_000));
    let check_in_at = |store: &Store| {
        store
            .get_session_wakeup(&waiting.id)
            .unwrap()
            .unwrap()
            .check_in_at
    };

    assert!(!store
        .defer_session_wakeup_check_in(&waiting.id, 61_000)
        .unwrap());
    assert!(!store
        .defer_session_wakeup_check_in(&waiting.id, 50_000)
        .unwrap());
    assert_eq!(check_in_at(&store), Some(61_000));

    assert!(store
        .defer_session_wakeup_check_in(&waiting.id, 90_000)
        .unwrap());
    assert_eq!(check_in_at(&store), Some(90_000));
    // The arming is the same one: only its check-in moved.
    assert_eq!(
        store
            .get_session_wakeup(&waiting.id)
            .unwrap()
            .unwrap()
            .created_at,
        1_000
    );

    let mut unset = wakeup(&waiting, &[&busy], 2_000);
    unset.check_in_at = None;
    arm(&store, &unset);
    assert!(!store
        .defer_session_wakeup_check_in(&waiting.id, 90_000)
        .unwrap());
    assert_eq!(check_in_at(&store), None);
    // A session with no wake-up has nothing to move.
    assert!(!store
        .defer_session_wakeup_check_in(&busy.id, 90_000)
        .unwrap());
}

#[test]
fn an_unreadable_row_reads_as_waiting_on_nothing() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let healthy = running_session(&store, "another project");
    let child = running_session(&store, "one");
    arm(&store, &wakeup(&healthy, &[&child], 2_000));
    {
        let conn = store.hold_connection();
        conn.execute(
            "INSERT INTO session_wakeups (session_id, mode, targets, check_in_at, created_at)
             VALUES (?1, 'all', 'not json', NULL, 1000)",
            params![waiting.id],
        )
        .unwrap();
        // The schema itself refuses a mode this build does not know.
        assert!(conn
            .execute(
                "UPDATE session_wakeups SET mode = 'most' WHERE session_id = ?1",
                params![waiting.id],
            )
            .is_err());
    }

    let wakeups = store.list_session_wakeups().unwrap();
    assert_eq!(wakeups.len(), 2);
    assert_eq!(wakeups[0].session_id, waiting.id);
    assert!(wakeups[0].targets.is_empty());
    assert_eq!(wakeups[1].targets.len(), 1);
}

// =============================================================================
// The signal
// =============================================================================

#[test]
fn arming_and_clearing_raise_the_status_signal() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let child = running_session(&store, "one");
    let raises = || store.session_status_signal().raises();

    let before = raises();
    arm(&store, &wakeup(&waiting, &[&child], 1_000));
    assert!(raises() > before, "arming");

    let before = raises();
    assert!(!store
        .delete_session_wakeup_armed_at(&waiting.id, 999)
        .unwrap());
    assert_eq!(raises(), before, "a delete that removed nothing");

    assert!(store
        .delete_session_wakeup_armed_at(&waiting.id, 1_000)
        .unwrap());
    assert!(raises() > before, "removing the arming");

    arm(&store, &wakeup(&waiting, &[&child], 2_000));
    let before = raises();
    assert!(store.delete_session_wakeup(&waiting.id).unwrap());
    assert!(raises() > before, "clearing");
    let before = raises();
    assert!(!store.delete_session_wakeup(&waiting.id).unwrap());
    assert_eq!(raises(), before, "clearing nothing");
}

/// A queued follow-up holds a wake-up back, so taking it away is something
/// the wake-up service has to hear about at once, not on its next tick.
#[test]
fn removing_a_queued_follow_up_raises_the_status_signal() {
    let store = Store::in_memory().unwrap();
    let waiting = running_session(&store, "project");
    let queued = store
        .add_queued_session_message(&waiting.id, "and another thing", &[], None)
        .unwrap();
    let raises = || store.session_status_signal().raises();

    let before = raises();
    assert!(store.delete_queued_session_message(&queued.id).unwrap());
    assert!(raises() > before, "removing the follow-up");

    let before = raises();
    assert!(!store.delete_queued_session_message(&queued.id).unwrap());
    assert_eq!(raises(), before, "removing nothing");
}

// =============================================================================
// The delivery claim
// =============================================================================

/// A delivery whose decision still stands, whatever the rows say now.
fn as_decided(_: &WakeupSnapshot) -> bool {
    true
}

/// The claim a delivery makes takes the row only as the delivery was decided:
/// still `completed`, with the same arming still armed.
#[test]
fn the_wakeup_claim_takes_a_completed_row_with_that_arming_and_nothing_else() {
    let store = Store::in_memory().unwrap();
    let child = running_session(&store, "one");
    let status = |id: &str| store.get_session(id).unwrap().unwrap().status;

    // Still running: nothing to claim.
    let waiting = running_session(&store, "project");
    arm(&store, &wakeup(&waiting, &[&child], 1_000));
    assert!(!store
        .transition_to_running_for_wakeup(&waiting.id, None, 1_000, as_decided)
        .unwrap());

    // Ended stopped or failed since the decision was read: the plain claim
    // would take these rows, this one leaves them for the wake-up's removal.
    for (ended, reason) in [
        (SessionStatus::Cancelled, CompletionReason::Interrupted),
        (SessionStatus::Error, CompletionReason::Crashed),
    ] {
        let waiting = running_session(&store, "project");
        arm(&store, &wakeup(&waiting, &[&child], 1_000));
        assert!(store
            .transition_from_running(&waiting.id, ended.clone(), None, Some(&reason))
            .unwrap());
        assert!(
            !store
                .transition_to_running_for_wakeup(&waiting.id, None, 1_000, as_decided)
                .unwrap(),
            "{ended:?}"
        );
        assert_eq!(status(&waiting.id), ended);
    }

    // Completed, but the wake-up was cleared ("Stop waiting"), or the
    // session has armed another since.
    let waiting = running_session(&store, "project");
    complete(&store, &waiting.id);
    arm(&store, &wakeup(&waiting, &[&child], 1_000));
    assert!(store.delete_session_wakeup(&waiting.id).unwrap());
    assert!(!store
        .transition_to_running_for_wakeup(&waiting.id, None, 1_000, as_decided)
        .unwrap());
    arm(&store, &wakeup(&waiting, &[&child], 2_000));
    assert!(!store
        .transition_to_running_for_wakeup(&waiting.id, None, 1_000, as_decided)
        .unwrap());
    assert_eq!(status(&waiting.id), SessionStatus::Completed);

    // As decided: claimed, with the row written as any resume writes it and
    // the write announced.
    let before = store.session_status_signal().raises();
    assert!(store
        .transition_to_running_for_wakeup(&waiting.id, None, 2_000, as_decided)
        .unwrap());
    assert!(store.session_status_signal().raises() > before);
    let claimed = store.get_session(&waiting.id).unwrap().unwrap();
    assert_eq!(claimed.status, SessionStatus::Running);
    assert_eq!(claimed.completion_reason, None);
    assert_eq!(claimed.agent_id.as_deref(), Some("acp-1"));
    // The claim spends the wake-up: it goes in the same transaction, so the
    // woken turn never runs, or ends, with it still armed.
    assert_eq!(store.get_session_wakeup(&waiting.id).unwrap(), None);
    assert!(!store
        .delete_session_wakeup_armed_at(&waiting.id, 2_000)
        .unwrap());
}

/// The claim asks the delivery whether it is still due, on the wake-up's
/// snapshot as it is at the claim and not as the delivery first read it: a
/// message queued for the session since is in it. A delivery that says no
/// claims nothing.
#[test]
fn the_wakeup_claim_asks_the_delivery_again_on_the_rows_as_they_are_now() {
    let store = Store::in_memory().unwrap();
    let child = running_session(&store, "one");
    let waiting = running_session(&store, "project");
    complete(&store, &waiting.id);
    let armed = wakeup(&waiting, &[&child], 1_000);
    arm(&store, &armed);
    let decided_on = store.session_wakeup_snapshot(&waiting.id).unwrap().unwrap();
    assert!(!decided_on.has_queued_message);
    assert_eq!(decided_on.message_claimed_at, None);

    // After the decision: a reply to the session is queued for it (held,
    // as one sent during a project transfer is), its send begins, and the
    // target finishes.
    let queued = store
        .add_queued_session_message_held_for_transfer(&waiting.id, "one more thing", &[], None)
        .unwrap();
    let claimed_at = store
        .claim_queued_session_message(&queued.id)
        .unwrap()
        .expect("the message is claimed for sending")
        .claimed_at;
    assert!(claimed_at.is_some());
    complete(&store, &child.id);

    let before = store.session_status_signal().raises();
    let mut asked = 0;
    let claimed = store
        .transition_to_running_for_wakeup(&waiting.id, None, 1_000, |snapshot| {
            asked += 1;
            assert_eq!(snapshot.wakeup, armed);
            assert!(snapshot.has_queued_message);
            assert_eq!(snapshot.message_claimed_at, claimed_at);
            assert_eq!(
                snapshot.targets[0].as_ref().map(|target| &target.status),
                Some(&SessionStatus::Completed)
            );
            assert_eq!(
                snapshot.session.as_ref().map(|session| &session.status),
                Some(&SessionStatus::Completed)
            );
            false
        })
        .unwrap();
    assert_eq!(asked, 1);
    assert!(!claimed);
    assert_eq!(
        store.get_session(&waiting.id).unwrap().unwrap().status,
        SessionStatus::Completed
    );
    assert_eq!(store.session_status_signal().raises(), before);
    assert_eq!(store.get_session_wakeup(&waiting.id).unwrap(), Some(armed));

    // The write connection was let go of: the store still writes.
    assert!(store
        .release_queued_session_message(&queued.id, None)
        .unwrap());
}

/// A delivery is not asked about a wake-up that is gone, or about another
/// arming than the one it decided on: there is nothing of its own to judge.
#[test]
fn the_wakeup_claim_does_not_ask_about_another_arming() {
    let store = Store::in_memory().unwrap();
    let child = running_session(&store, "one");
    let waiting = running_session(&store, "project");
    complete(&store, &waiting.id);
    let not_asked = |_: &WakeupSnapshot| -> bool { panic!("asked about another arming") };

    assert!(!store
        .transition_to_running_for_wakeup(&waiting.id, None, 1_000, not_asked)
        .unwrap());
    arm(&store, &wakeup(&waiting, &[&child], 2_000));
    assert!(!store
        .transition_to_running_for_wakeup(&waiting.id, None, 1_000, not_asked)
        .unwrap());
    assert_eq!(
        store.get_session(&waiting.id).unwrap().unwrap().status,
        SessionStatus::Completed
    );
}

// =============================================================================
// Many sessions in one read
// =============================================================================

#[test]
fn the_wake_ups_of_many_sessions_are_read_under_one_reader() {
    let store = Store::in_memory().unwrap();
    let repo = running_session(&store, "repo work");
    let first = running_session(&store, "first project");
    let second = running_session(&store, "second project");
    let idle = running_session(&store, "waits on nothing");
    let unasked = running_session(&store, "not asked about");
    arm(&store, &wakeup(&first, &[&repo], 1_000));
    let mut any = wakeup(&second, &[&repo, &idle], 2_000);
    any.mode = WakeupMode::Any;
    any.check_in_at = None;
    arm(&store, &any);
    arm(&store, &wakeup(&unasked, &[&repo], 3_000));

    let asked = vec![
        idle.id.clone(),
        second.id.clone(),
        "no-such-session".to_string(),
        first.id.clone(),
        // Named twice: read once.
        second.id.clone(),
    ];
    let watcher = store.watch_calls();
    let armed = store.get_session_wakeups(&asked).unwrap();
    let at_once = watcher.calls();
    for session_id in &asked {
        store.get_session_wakeup(session_id).unwrap();
    }
    let one_at_a_time = watcher.calls();
    drop(watcher);

    // The armed ones among those asked about, each as the one-session read
    // gives it.
    let mut sessions: Vec<_> = armed.keys().cloned().collect();
    sessions.sort();
    let mut expected = vec![first.id.clone(), second.id.clone()];
    expected.sort();
    assert_eq!(sessions, expected);
    for session_id in &expected {
        assert_eq!(
            armed.get(session_id),
            store.get_session_wakeup(session_id).unwrap().as_ref()
        );
    }
    assert_eq!(armed[&second.id], any);

    assert_eq!(at_once.len(), 1, "{at_once:?}");
    assert!(!at_once[0].write, "{at_once:?}");
    assert!(
        at_once[0].at.contains("store/session_wakeups.rs"),
        "{at_once:?}"
    );
    // What the same answer cost before: a reader per session.
    assert_eq!(one_at_a_time.len(), asked.len(), "{one_at_a_time:?}");
}

/// One row this build cannot decode costs its own session its answer and no
/// other: a list that asks about its sessions together still hears about the
/// rest, as it did when it asked about each on its own. Asked about alone,
/// the row is still an error.
#[test]
fn a_row_that_cannot_be_decoded_is_left_out_of_a_batch_and_logged() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::deferred_log::capture;

    let store = Store::in_memory().unwrap();
    let repo = running_session(&store, "repo work");
    let first = running_session(&store, "first asked about");
    let broken = running_session(&store, "its row cannot be decoded");
    let last = running_session(&store, "last asked about");
    arm(&store, &wakeup(&first, &[&repo], 1_000));
    arm(&store, &wakeup(&broken, &[&repo], 2_000));
    arm(&store, &wakeup(&last, &[&repo], 3_000));
    // Text that is no number stays text in an INTEGER column.
    store
        .hold_connection()
        .execute(
            "UPDATE session_wakeups SET created_at = 'yesterday' WHERE session_id = ?1",
            params![broken.id],
        )
        .unwrap();
    assert!(store.get_session_wakeup(&broken.id).is_err());

    let written: Rc<RefCell<Vec<(log::Level, String)>>> = Rc::default();
    let capturing = capture::lines({
        let written = Rc::clone(&written);
        move |level, line| written.borrow_mut().push((level, line.to_string()))
    });
    let asked = vec![first.id.clone(), broken.id.clone(), last.id.clone()];
    let armed = store
        .get_session_wakeups(&asked)
        .expect("the sessions whose rows can be read are answered for");
    drop(capturing);

    let mut sessions: Vec<_> = armed.keys().cloned().collect();
    sessions.sort();
    let mut expected = vec![first.id.clone(), last.id.clone()];
    expected.sort();
    assert_eq!(sessions, expected);
    for session_id in &expected {
        assert_eq!(
            armed.get(session_id),
            store.get_session_wakeup(session_id).unwrap().as_ref()
        );
    }
    // The row is named, so the gap in the list can be traced to it.
    let written = written.borrow();
    let about_the_row: Vec<_> = written
        .iter()
        .filter(|(_, line)| line.contains(&broken.id))
        .collect();
    assert_eq!(about_the_row.len(), 1, "{written:?}");
    assert_eq!(about_the_row[0].0, log::Level::Warn, "{written:?}");
    assert!(
        about_the_row[0].1.contains("cannot be decoded"),
        "{written:?}"
    );
}

/// The list a pass works from leaves the same row out. Failing on it, the
/// list failed every pass, and no session at all was woken for as long as
/// the row was there.
#[test]
fn a_row_that_cannot_be_decoded_is_left_out_of_the_list_and_logged() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::deferred_log::capture;

    let store = Store::in_memory().unwrap();
    let repo = running_session(&store, "repo work");
    let first = running_session(&store, "armed first");
    let broken = running_session(&store, "its row cannot be decoded");
    let last = running_session(&store, "armed last");
    let earliest = wakeup(&first, &[&repo], 1_000);
    let latest = wakeup(&last, &[&repo], 3_000);
    arm(&store, &earliest);
    arm(&store, &wakeup(&broken, &[&repo], 2_000));
    arm(&store, &latest);
    // Text that is no number stays text in an INTEGER column.
    store
        .hold_connection()
        .execute(
            "UPDATE session_wakeups SET check_in_at = 'tomorrow' WHERE session_id = ?1",
            params![broken.id],
        )
        .unwrap();
    assert!(store.get_session_wakeup(&broken.id).is_err());

    let written = Rc::new(RefCell::new(Vec::new()));
    let capturing = capture::lines({
        let written = Rc::clone(&written);
        move |level, line| written.borrow_mut().push((level, line.to_string()))
    });
    let listed = store
        .list_session_wakeups()
        .expect("the wake-ups whose rows can be read are listed");
    drop(capturing);

    // The rest, oldest first, as a pass takes them.
    assert_eq!(listed, vec![earliest, latest]);
    let written = written.borrow();
    let about_the_row: Vec<_> = written
        .iter()
        .filter(|(_, line)| line.contains(&broken.id))
        .collect();
    assert_eq!(about_the_row.len(), 1, "{written:?}");
    assert_eq!(about_the_row[0].0, log::Level::Warn, "{written:?}");
    assert!(
        about_the_row[0].1.contains("cannot be decoded")
            && about_the_row[0].1.contains("the list of armed wake-ups"),
        "{written:?}"
    );

    // Arming again writes every column, and the session is listed.
    let rearmed = wakeup(&broken, &[&repo], 4_000);
    arm(&store, &rearmed);
    assert_eq!(store.list_session_wakeups().unwrap().last(), Some(&rearmed));
}

/// The row is met by every pass and by every request that names its
/// session, for as long as it is there. It is logged by the first read that
/// meets it and by no read after, whichever kind; another such row gets a
/// line of its own; and a session that arms again and whose new row cannot
/// be decoded either is reported again, since that is another row.
#[test]
fn a_row_that_cannot_be_decoded_is_logged_once_however_often_it_is_read() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::deferred_log::capture;

    let store = Store::in_memory().unwrap();
    let repo = running_session(&store, "repo work");
    let broken = running_session(&store, "its row cannot be decoded");
    let other = running_session(&store, "nor can this one's");
    let fine = running_session(&store, "armed");
    let armed = wakeup(&fine, &[&repo], 3_000);
    arm(&store, &wakeup(&broken, &[&repo], 1_000));
    arm(&store, &wakeup(&other, &[&repo], 2_000));
    arm(&store, &armed);
    // Text that is no number stays text in an INTEGER column.
    let break_row = |session_id: &str| {
        store
            .hold_connection()
            .execute(
                "UPDATE session_wakeups SET created_at = 'yesterday' WHERE session_id = ?1",
                params![session_id],
            )
            .unwrap();
    };
    break_row(&broken.id);

    let written: Rc<RefCell<Vec<(log::Level, String)>>> = Rc::default();
    let capturing = capture::lines({
        let written = Rc::clone(&written);
        move |level, line| written.borrow_mut().push((level, line.to_string()))
    });
    let lines_about = |session_id: &str| {
        written
            .borrow()
            .iter()
            .filter(|(_, line)| line.contains(session_id))
            .count()
    };
    let asked = vec![broken.id.clone(), other.id.clone(), fine.id.clone()];

    // Passes and list requests, as they come: every one leaves the row out.
    for _ in 0..3 {
        assert_eq!(store.list_session_wakeups().unwrap().len(), 2);
        assert_eq!(store.get_session_wakeups(&asked).unwrap().len(), 2);
    }
    assert_eq!(lines_about(&broken.id), 1, "{:?}", written.borrow());
    assert_eq!(lines_about(&other.id), 0, "{:?}", written.borrow());

    // A second row is a second line, and one line only.
    break_row(&other.id);
    for _ in 0..3 {
        assert_eq!(store.get_session_wakeups(&asked).unwrap().len(), 1);
        assert_eq!(store.list_session_wakeups().unwrap(), vec![armed.clone()]);
    }
    assert_eq!(lines_about(&broken.id), 1, "{:?}", written.borrow());
    assert_eq!(lines_about(&other.id), 1, "{:?}", written.borrow());

    // Arming again replaces the row. If the new one cannot be decoded, it
    // is a row this process has not reported.
    arm(&store, &wakeup(&broken, &[&repo], 4_000));
    assert_eq!(store.list_session_wakeups().unwrap().len(), 2);
    assert_eq!(lines_about(&broken.id), 1, "{:?}", written.borrow());
    break_row(&broken.id);
    for _ in 0..2 {
        assert_eq!(store.list_session_wakeups().unwrap(), vec![armed.clone()]);
    }
    assert_eq!(lines_about(&broken.id), 2, "{:?}", written.borrow());
    drop(capturing);

    for (level, line) in written.borrow().iter() {
        assert_eq!(*level, log::Level::Warn, "{line}");
        assert!(line.contains("cannot be decoded"), "{line}");
    }
}

#[test]
fn asking_about_no_session_takes_no_connection() {
    let store = Store::in_memory().unwrap();
    let watcher = store.watch_calls();

    assert!(store.get_session_wakeups(&[]).unwrap().is_empty());

    assert_eq!(watcher.calls(), vec![]);
}

/// More sessions than one statement is given are read in several, on the
/// reader the first one took.
#[test]
fn more_sessions_than_one_statement_takes_are_still_one_reader() {
    let store = Store::in_memory().unwrap();
    let repo = running_session(&store, "repo work");
    let first = running_session(&store, "first asked about");
    let last = running_session(&store, "last asked about");
    arm(&store, &wakeup(&first, &[&repo], 1_000));
    arm(&store, &wakeup(&last, &[&repo], 2_000));

    let mut asked = vec![first.id.clone()];
    asked.extend((0..IDS_PER_STATEMENT * 2).map(|n| format!("no-such-session-{n}")));
    asked.push(last.id.clone());

    let watcher = store.watch_calls();
    let armed = store.get_session_wakeups(&asked).unwrap();
    let calls = watcher.calls();

    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(armed.len(), 2);
    assert_eq!(armed[&first.id].created_at, 1_000);
    assert_eq!(armed[&last.id].created_at, 2_000);
}
