//! Independent commit sessions behind the network gate.
//!
//! A network pause of one follows the rules its phase has for any pause.
//! While it implements it is resumed in its side worktree, beside whatever
//! the branch is doing and held only to the parallel cap. While it lands it
//! is not resumed at all: it goes back on its branch's queue. In both it is
//! a network-paused session like any other to the gate: it waits for the
//! gate, it can be the probe, and a probe of it that fails again is paced
//! and charged.

use super::*;
use crate::session_commands::{claim_startable_queued_sessions, independent_implement_slot_free};
use crate::store::{Branch, Commit, IndependentPhase, Project};

fn branch(store: &Store) -> Branch {
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    branch
}

/// A serial session at work in the branch's own worktree.
fn branch_work(store: &Store, branch: &Branch) -> Session {
    let session = Session::new_running("branch work", Path::new("/tmp"))
        .with_agent("agent-serial")
        .with_branch(&branch.id);
    store.create_session(&session).unwrap();
    store
        .create_commit(&Commit::new_with_sha(&branch.id, "abc123").with_session(&session.id))
        .unwrap();
    session
}

/// An independent commit session implementing in its side worktree.
fn implementing(store: &Store, branch: &Branch) -> Session {
    let session = Session::new_running("parallel", Path::new("/tmp/side"))
        .with_agent("agent-parallel")
        .with_branch(&branch.id)
        .as_independent();
    store.create_session(&session).unwrap();
    store
        .create_commit(&Commit::new_pending(&branch.id).with_session(&session.id))
        .unwrap();
    session
}

/// An independent commit session in the middle of its integration turn.
fn integrating(store: &Store, branch: &Branch) -> Session {
    let session = implementing(store, branch);
    assert!(store
        .set_session_independent_base_sha(&session.id, "1111111111111111111111111111111111111111")
        .unwrap());
    assert!(store
        .park_independent_session_for_integration(&session.id)
        .unwrap());
    assert!(store
        .claim_independent_session_for_integration(&session.id)
        .unwrap());
    session
}

/// End an integration turn the way the runner ends one that could not reach
/// the provider: the phase goes back to waiting, then the row is paused.
fn fail_integration_on_network(
    store: &Store,
    scheduler: &RateLimitScheduler,
    session_id: &str,
    now: i64,
) {
    assert!(store
        .return_independent_session_to_awaiting_integration(session_id)
        .unwrap());
    fail_on_network(store, scheduler, session_id, now);
}

fn row(store: &Store, session_id: &str) -> Session {
    store.get_session(session_id).unwrap().unwrap()
}

/// A network-paused implementation is the gate's probe like any other row,
/// and resumes where it was working: the session in the branch's own
/// worktree, which would hold a paused serial session, does not hold it.
#[test]
fn a_network_paused_implementation_probes_beside_the_branchs_own_work() {
    let store = Arc::new(Store::in_memory().unwrap());
    let scheduler = RateLimitScheduler::new();
    let branch = branch(&store);
    branch_work(&store, &branch);
    let paused = implementing(&store, &branch);
    let now = crate::store::now_timestamp();
    fail_on_network(&store, &scheduler, &paused.id, now);
    assert!(row(&store, &paused.id).will_auto_resume);

    assert_eq!(
        tick(&scheduler, &store, now),
        std::slice::from_ref(&paused.id)
    );
    assert_eq!(scheduler.network_turn(now), NetworkTurn::Hold);
    let resumed = row(&store, &paused.id);
    assert_eq!(resumed.status, SessionStatus::Running);
    assert_eq!(
        resumed.independent_phase,
        Some(IndependentPhase::Implementing)
    );
}

/// With the parallel slots taken the implementation is deferred, not
/// claimed, so it is not the probe either: the gate stays closed and the
/// next network row probes on the same tick. The deferred row keeps its
/// promise and its retry budget, and resumes once a slot is free and the
/// gate has opened.
#[test]
fn a_network_paused_implementation_without_a_slot_leaves_the_probe_to_the_next_row() {
    let store = Arc::new(Store::in_memory().unwrap());
    let scheduler = RateLimitScheduler::new();
    let branch = branch(&store);
    let paused = implementing(&store, &branch);
    let now = crate::store::now_timestamp();
    fail_on_network(&store, &scheduler, &paused.id, now);
    // Paused, it stopped counting against the cap, and others took the slots.
    let mut others = Vec::new();
    while independent_implement_slot_free(&store, &branch.id).unwrap() {
        others.push(implementing(&store, &branch));
    }
    let serial = running_session(&store);
    fail_on_network(&store, &scheduler, &serial.id, now);

    assert_eq!(
        tick(&scheduler, &store, now),
        std::slice::from_ref(&serial.id)
    );
    let waiting = row(&store, &paused.id);
    assert_eq!(waiting.status, SessionStatus::Paused);
    assert!(waiting.will_auto_resume);
    assert_eq!(recovery(&store, &paused.id).attempt, 0);

    // The serial probe gets through, and one of the others is done
    // implementing: the gate is open and a slot is free.
    agent_replies(&store, &serial.id);
    assert!(store
        .park_independent_session_for_integration(&others[0].id)
        .unwrap());
    assert_eq!(
        tick(&scheduler, &store, now),
        std::slice::from_ref(&paused.id)
    );
    assert_eq!(scheduler.network_turn(now), NetworkTurn::Resume);
}

/// A network-paused integration goes back on its branch's queue as the
/// gate's probe. The scheduler starts nothing itself; the landing the queue
/// starts is what tries the network. If that fails on the network again it
/// is a failed probe: no attempt is spent, and the row is not put back on
/// the queue until the probe delay is out, where an unwatched one was due
/// again on the very next tick.
#[test]
fn a_network_paused_integration_goes_back_on_the_queue_as_the_probe() {
    let store = Arc::new(Store::in_memory().unwrap());
    let scheduler = RateLimitScheduler::new();
    let branch = branch(&store);
    let landing = integrating(&store, &branch);
    let now = crate::store::now_timestamp();
    fail_integration_on_network(&store, &scheduler, &landing.id, now);
    let paused = row(&store, &landing.id);
    assert_eq!(paused.status, SessionStatus::Paused);
    assert_eq!(
        paused.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert!(paused.will_auto_resume);

    assert!(tick(&scheduler, &store, now).is_empty());
    let queued = row(&store, &landing.id);
    assert_eq!(queued.status, SessionStatus::Queued);
    assert!(!queued.will_auto_resume);
    assert_eq!(scheduler.network_turn(now), NetworkTurn::Hold);

    // The queue reaches it, and its turn fails on the network again.
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![landing.id.clone()]
    );
    assert!(tick(&scheduler, &store, now + 15_000).is_empty());
    assert_eq!(scheduler.network_turn(now + 15_000), NetworkTurn::Hold);
    let failed_at = now + 20_000;
    fail_integration_on_network(&store, &scheduler, &landing.id, failed_at);

    let state = recovery(&store, &landing.id);
    assert_eq!(state.attempt, 0);
    assert_eq!(state.gave_up_at, None);
    assert_eq!(state.next_retry_at, Some(failed_at));
    assert!(tick(&scheduler, &store, failed_at + BASE_PROBE_DELAY_MS - 1).is_empty());
    assert_eq!(row(&store, &landing.id).status, SessionStatus::Paused);

    assert!(tick(&scheduler, &store, failed_at + BASE_PROBE_DELAY_MS).is_empty());
    assert_eq!(row(&store, &landing.id).status, SessionStatus::Queued);
    assert_eq!(
        scheduler.network_turn(failed_at + BASE_PROBE_DELAY_MS),
        NetworkTurn::Hold
    );
}

/// The queue may not reach a requeued integration for a long time: the
/// branch moved on to other work when it paused. A row still `queued` on
/// the next tick is asking nothing of the network, so the gate gives it up
/// as a probe and the next network row probes at once.
#[test]
fn a_requeued_integration_still_waiting_for_its_branch_hands_the_probe_on() {
    let store = Arc::new(Store::in_memory().unwrap());
    let scheduler = RateLimitScheduler::new();
    let branch = branch(&store);
    let landing = integrating(&store, &branch);
    let now = crate::store::now_timestamp();
    fail_integration_on_network(&store, &scheduler, &landing.id, now);
    branch_work(&store, &branch);
    let other = running_session(&store);
    fail_on_network(&store, &scheduler, &other.id, now);

    assert!(tick(&scheduler, &store, now).is_empty());
    assert_eq!(row(&store, &landing.id).status, SessionStatus::Queued);
    assert_eq!(row(&store, &other.id).status, SessionStatus::Paused);

    assert_eq!(
        tick(&scheduler, &store, now + 15_000),
        std::slice::from_ref(&other.id)
    );
    assert_eq!(row(&store, &landing.id).status, SessionStatus::Queued);
}

/// A requeued integration can land with no agent turn: the branch has not
/// moved and is fast-forwarded, or the commits are on it already. That
/// asked nothing of the network. The run gives the probe up before it
/// writes the row, so the `completed` row is not read as a turn that got
/// its answer, and the gate stays shut for the next row to probe.
#[test]
fn a_requeued_integration_that_lands_without_a_turn_does_not_open_the_gate() {
    let store = Arc::new(Store::in_memory().unwrap());
    let scheduler = RateLimitScheduler::new();
    let branch = branch(&store);
    let landing = integrating(&store, &branch);
    let now = crate::store::now_timestamp();
    fail_integration_on_network(&store, &scheduler, &landing.id, now);
    let other = running_session(&store);
    fail_on_network(&store, &scheduler, &other.id, now);

    assert!(tick(&scheduler, &store, now).is_empty());
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![landing.id.clone()]
    );
    scheduler.abandon_network_probe(&landing.id, now);
    assert!(store
        .mark_independent_session_integrated(&landing.id)
        .unwrap());
    assert!(store
        .transition_from_running(
            &landing.id,
            SessionStatus::Completed,
            None,
            Some(&CompletionReason::TurnComplete),
        )
        .unwrap());

    assert_eq!(
        tick(&scheduler, &store, now),
        std::slice::from_ref(&other.id)
    );
    // The other row is a probe, not a normal resume: the gate is still shut.
    assert_eq!(scheduler.network_turn(now), NetworkTurn::Hold);
}

/// Giving a probe up is for the session that is the probe. A landing
/// without a turn by any other session leaves a running probe alone.
#[test]
fn a_landing_without_a_turn_leaves_another_sessions_probe_alone() {
    let store = Arc::new(Store::in_memory().unwrap());
    let scheduler = RateLimitScheduler::new();
    let now = crate::store::now_timestamp();
    let sessions = network_paused_sessions(&store, &scheduler, 2, now);
    assert_eq!(tick(&scheduler, &store, now), [sessions[0].clone()]);

    scheduler.abandon_network_probe("some-other-session", now);

    assert!(tick(&scheduler, &store, now).is_empty());
    assert_eq!(scheduler.network_turn(now), NetworkTurn::Hold);
}

/// The turn of a requeued integration that reaches the provider is the
/// probe getting through: the gate opens and the rest resume.
#[test]
fn a_requeued_integration_whose_turn_reaches_the_provider_opens_the_gate() {
    let store = Arc::new(Store::in_memory().unwrap());
    let scheduler = RateLimitScheduler::new();
    let branch = branch(&store);
    let landing = integrating(&store, &branch);
    let now = crate::store::now_timestamp();
    fail_integration_on_network(&store, &scheduler, &landing.id, now);
    let other = running_session(&store);
    fail_on_network(&store, &scheduler, &other.id, now);

    assert!(tick(&scheduler, &store, now).is_empty());
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![landing.id.clone()]
    );
    agent_replies(&store, &landing.id);

    assert_eq!(
        tick(&scheduler, &store, now),
        std::slice::from_ref(&other.id)
    );
    assert_eq!(scheduler.network_turn(now), NetworkTurn::Resume);
}
