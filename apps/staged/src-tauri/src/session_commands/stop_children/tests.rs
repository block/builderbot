//! A Stop of a project session and the repo sessions it started: which of
//! them it cancels, which it leaves, and that nothing but a Stop does it,
//! or a delete of a session the user stopped, which can outrun the Stop's
//! own task.
//!
//! The Stop is the transports' own body, run up to the task that cancels
//! the children (`stop_session_and_children`), which the test then waits
//! for. What each child comes to, state by state, is
//! `project_mcp::cancel`'s to test; here it is which children.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use super::super::{cancel_session_without_runner, stop_session_and_children};
use super::*;
use crate::project_mcp::cancel::tests::Fixture;
use crate::session_queue::KickSource;
use crate::session_runner::ExternalSessionRegistration;
use crate::store::{CompletionReason, Session, SessionStatus};

/// The user's Stop of `session_id`, and the wait for the task it started
/// to cancel that session's repo sessions. Returns whether it started one.
fn stop(f: &Fixture, session_id: &str) -> bool {
    let slot = Mutex::new(Some(Arc::clone(&f.store)));
    let cascade = stop_session_and_children(&f.registry, &slot, f.app.handle(), session_id)
        .expect("the Stop itself");
    match cascade {
        Some(task) => {
            tauri::async_runtime::block_on(task).expect("the task cancelling the children");
            true
        }
        None => false,
    }
}

/// Stopping a project session mid-turn stops what it started: the repo
/// session that is running, the ones queued behind it, one that is just
/// starting, one parked on a provider limit, and an independent commit
/// session waiting to land. Each ends as the project session's own
/// `cancel_repo_session` would have ended it.
#[test]
fn stopping_a_running_project_session_cancels_its_running_and_queued_children() {
    let f = Fixture::new();
    let turn = f.registry.register_external(&f.parent.id);
    let (running, running_turn) = f.running_child(&f.parent.id, "commit");
    let queued = [
        f.queued_child(&f.parent.id, "commit"),
        f.queued_child(&f.parent.id, "note"),
        f.queued_child(&f.parent.id, "review"),
    ];
    let starting = f.starting_child(&f.parent.id, "note");
    let paused = f.paused_child(&f.parent.id, "commit");
    let waiting_to_land = f.child_awaiting_integration(&f.parent.id);

    assert!(stop(&f, &f.parent.id));

    // The project session's own turn was stopped, as a user's Stop.
    assert!(turn.token().is_cancelled());
    assert_eq!(
        f.registry.cancellation_completion_reason(&f.parent.id),
        Some(CompletionReason::Interrupted)
    );

    f.assert_turn_cancelled(&running.id, &running_turn);
    for child in queued.iter().chain([&paused, &waiting_to_land]) {
        f.assert_cancelled(&child.id);
        assert_eq!(f.events_for(&child.id).len(), 1, "{}", child.prompt);
    }
    let starting_turn = f.registry.register_external(&starting.id);
    f.assert_turn_cancelled(&starting.id, &starting_turn);

    // Nothing is left for the queue to start, or for a badge to show as
    // still in flight but the two turns their runners are ending.
    let mut in_flight = f
        .store
        .list_unended_repo_child_session_ids(&f.parent.id)
        .unwrap();
    in_flight.sort();
    let mut ending = vec![running.id.clone(), starting.id.clone()];
    ending.sort();
    assert_eq!(in_flight, ending);
    // The branch was told each time a row left its queue.
    assert!(f
        .kicker
        .kicked()
        .iter()
        .all(|kick| *kick == (f.branch.id.clone(), KickSource::Mcp)));
    assert_eq!(f.kicker.kicked().len(), 5);
}

/// The queued children are cancelled before the running one is. Cancelling
/// a running session frees its branch, and the queue would otherwise start
/// the next of them only for it to be stopped.
#[test]
fn the_queued_children_are_cancelled_before_the_branch_is_freed() {
    let f = Fixture::new();
    let (running, _running_turn) = f.running_child(&f.parent.id, "commit");
    let queued = f.queued_child(&f.parent.id, "commit");
    let waiting_to_land = f.child_awaiting_integration(&f.parent.id);

    let children = f
        .store
        .list_unended_repo_child_session_ids(&f.parent.id)
        .unwrap();

    assert_eq!(children, vec![queued.id, waiting_to_land.id, running.id]);
}

/// A project session with no turn to stop takes the Stop's store-write
/// fallback: one that is queued, one parked on a provider limit, and one
/// whose row says `running` with nothing registered. Each is as much a
/// Stop as the registry's, and cancels the children as that one does.
#[test]
fn stopping_a_project_session_that_has_no_runner_cancels_its_children_too() {
    type Park = fn(&Fixture) -> Session;
    let cases: [(&str, Park); 3] = [
        ("running, unregistered", |f| f.another_parent()),
        ("queued", |f| {
            let parent = Session::new_queued("queued project session");
            f.store.create_session(&parent).unwrap();
            parent
        }),
        ("paused", |f| {
            let parent = f.another_parent();
            assert!(f
                .store
                .transition_running_to_rate_limited(&parent.id, Some("rate limit"), None, None)
                .unwrap());
            parent
        }),
    ];
    for (case, park) in cases {
        let f = Fixture::new();
        let parent = park(&f);
        let queued = f.queued_child(&parent.id, "note");
        let (running, running_turn) = f.running_child(&parent.id, "commit");

        assert!(stop(&f, &parent.id), "{case}");

        let row = f.row(&parent.id);
        assert_eq!(row.status, SessionStatus::Cancelled, "{case}");
        assert_eq!(
            row.completion_reason,
            Some(CompletionReason::Interrupted),
            "{case}"
        );
        f.assert_cancelled(&queued.id);
        f.assert_turn_cancelled(&running.id, &running_turn);
    }
}

/// Children that have completed, failed or been cancelled are not stopped
/// again: their rows are as they were, with the reason they ended for,
/// their artifacts are still there, and nothing is announced about them.
#[test]
fn children_that_have_ended_are_left_untouched_with_their_artifacts() {
    let f = Fixture::new();
    let _turn = f.registry.register_external(&f.parent.id);
    let ended = [
        f.ended_child(
            &f.parent.id,
            "commit",
            SessionStatus::Completed,
            CompletionReason::TurnComplete,
        ),
        f.ended_child(
            &f.parent.id,
            "note",
            SessionStatus::Error,
            CompletionReason::Unknown,
        ),
        f.ended_child(
            &f.parent.id,
            "review",
            SessionStatus::Cancelled,
            CompletionReason::Interrupted,
        ),
    ];
    let before: Vec<_> = ended.iter().map(|child| f.row_json(&child.id)).collect();

    assert!(stop(&f, &f.parent.id));

    let after: Vec<_> = ended.iter().map(|child| f.row_json(&child.id)).collect();
    assert_eq!(after, before);
    assert!(f
        .store
        .get_commit_by_session(&ended[0].id)
        .unwrap()
        .is_some());
    assert!(f.store.get_note_by_session(&ended[1].id).unwrap().is_some());
    assert!(f
        .store
        .get_review_by_session(&ended[2].id)
        .unwrap()
        .is_some());
    for child in &ended {
        assert!(f.events_for(&child.id).is_empty(), "{}", child.prompt);
    }
    assert!(f.kicker.kicked().is_empty());
}

/// A project session whose turn ends by itself leaves its repo sessions
/// alone: it ends its turn with them running on purpose, to be woken when
/// they end. Completed, failed, and paused on a provider limit or a lost
/// network are each written here as the runner writes them. A Stop that
/// then arrives for one that has ended finds nothing live, and does not
/// reach back for the children either.
#[test]
fn a_project_session_that_ends_by_itself_does_not_stop_its_children() {
    type End = fn(&Fixture, &str);
    let endings: [(&str, bool, End); 4] = [
        ("completed", true, |f, id| {
            assert!(f
                .store
                .transition_from_running(
                    id,
                    SessionStatus::Completed,
                    None,
                    Some(&CompletionReason::TurnComplete),
                )
                .unwrap());
        }),
        ("failed", true, |f, id| {
            assert!(f
                .store
                .transition_from_running(
                    id,
                    SessionStatus::Error,
                    Some("the agent exited"),
                    Some(&CompletionReason::Unknown),
                )
                .unwrap());
        }),
        ("paused on a provider limit", false, |f, id| {
            assert!(f
                .store
                .transition_running_to_rate_limited(id, Some("rate limit"), None, None)
                .unwrap());
        }),
        ("paused on a lost network", false, |f, id| {
            assert!(f
                .store
                .transition_running_to_rate_limited(
                    id,
                    Some("network error"),
                    None,
                    Some("network"),
                )
                .unwrap());
        }),
    ];
    for (ending, has_ended, end) in endings {
        let f = Fixture::new();
        let queued = f.queued_child(&f.parent.id, "note");
        let (running, running_turn) = f.running_child(&f.parent.id, "commit");
        let paused = f.paused_child(&f.parent.id, "commit");
        let before = [
            f.row_json(&queued.id),
            f.row_json(&running.id),
            f.row_json(&paused.id),
        ];

        end(&f, &f.parent.id);
        // A Stop for a session that is already over stops nothing. A
        // paused one has not ended, and a Stop of it is the user's: see
        // `stopping_a_project_session_that_has_no_runner_cancels_its_children_too`.
        if has_ended {
            assert!(!stop(&f, &f.parent.id), "{ending}");
        }

        let after = [
            f.row_json(&queued.id),
            f.row_json(&running.id),
            f.row_json(&paused.id),
        ];
        assert_eq!(after, before, "{ending}");
        assert!(!running_turn.token().is_cancelled(), "{ending}");
        assert!(f.kicker.kicked().is_empty(), "{ending}");
    }
}

/// The endings that are not the user's Stop but share its code leave the
/// children alone as well: the row write a Stop falls back to, made for a
/// quit, and the registry's cancel of the turn, made for a quit.
#[test]
fn a_quit_that_ends_a_project_session_does_not_stop_its_children() {
    let f = Fixture::new();
    let queued = f.queued_child(&f.parent.id, "note");
    let (running, running_turn) = f.running_child(&f.parent.id, "commit");
    let before = [f.row_json(&queued.id), f.row_json(&running.id)];

    let turn = f.registry.register_external(&f.parent.id);
    assert!(f
        .registry
        .cancel_with_completion_reason(&f.parent.id, CompletionReason::AppQuit));
    drop(turn);
    cancel_session_without_runner(
        &f.store,
        f.app.handle(),
        &f.parent.id,
        CompletionReason::AppQuit,
        KickSource::CancelFallback,
    );

    assert_eq!(f.row(&f.parent.id).status, SessionStatus::Cancelled);
    assert_eq!([f.row_json(&queued.id), f.row_json(&running.id)], before);
    assert!(!running_turn.token().is_cancelled());
    assert!(f.kicker.kicked().is_empty());
}

/// Only the stopped session's own repo sessions are cancelled. On the same
/// branch, in the same project: another project session's children, and
/// sessions the user started, queued and running. A diagram sub-session of
/// the stopped session is not a repo session, and is not cancelled as one.
#[test]
fn sessions_the_stopped_session_did_not_start_are_not_cancelled() {
    let f = Fixture::new();
    let _turn = f.registry.register_external(&f.parent.id);
    let own = f.queued_child(&f.parent.id, "commit");

    let other_parent = f.another_parent();
    let other_turn = f.registry.register_external(&other_parent.id);
    let others_queued = f.queued_child(&other_parent.id, "commit");
    let (others_running, others_running_turn) = f.running_child(&other_parent.id, "note");

    let users_queued = Session::new_queued("the user's queued").with_branch(&f.branch.id);
    f.store.create_session(&users_queued).unwrap();
    let users_running = Session::new_queued("the user's running").with_branch(&f.branch.id);
    f.store.create_session(&users_running).unwrap();
    f.store
        .transition_queued_to_running(&users_running.id)
        .unwrap();
    let users_running_turn = f.registry.register_external(&users_running.id);

    let diagram = Session::new_running("diagram", std::path::Path::new("/tmp"))
        .with_parent_session(&f.parent.id);
    f.store.create_session(&diagram).unwrap();
    let diagram_turn = f.registry.register_external(&diagram.id);

    let untouched = [
        &other_parent,
        &others_queued,
        &others_running,
        &users_queued,
        &users_running,
        &diagram,
    ];
    let before: Vec<_> = untouched.iter().map(|s| f.row_json(&s.id)).collect();

    assert!(stop(&f, &f.parent.id));

    f.assert_cancelled(&own.id);
    let after: Vec<_> = untouched.iter().map(|s| f.row_json(&s.id)).collect();
    assert_eq!(after, before);
    for turn in [
        &other_turn,
        &others_running_turn,
        &users_running_turn,
        &diagram_turn,
    ] {
        assert!(!turn.token().is_cancelled());
    }
    for session in untouched {
        assert!(f.events_for(&session.id).is_empty(), "{}", session.prompt);
    }
    assert_eq!(
        f.kicker.kicked(),
        vec![(f.branch.id.clone(), KickSource::Mcp)]
    );
}

/// A child whose cancel fails is logged and passed over: the ones after it
/// are still cancelled, and the count is of those that were.
#[test]
fn a_child_that_cannot_be_cancelled_does_not_keep_the_others_running() {
    let children: Vec<String> = ["first", "second", "third"].map(String::from).to_vec();
    let asked = AtomicUsize::new(0);

    let cancelled = cancel_each("parent", &children, |child| {
        asked.fetch_add(1, Ordering::SeqCst);
        if child == "second" {
            Err("the store was busy".to_string())
        } else {
            Ok(())
        }
    });

    assert_eq!(asked.load(Ordering::SeqCst), 3);
    assert_eq!(cancelled, 2);
}

/// The project session's own Stop does not depend on its children's. With
/// no store to find them in, a registered turn is still stopped and the
/// Stop still succeeds; there is just no task for the children.
#[test]
fn the_project_session_is_stopped_even_when_its_children_cannot_be_found() {
    let f = Fixture::new();
    let turn = f.registry.register_external(&f.parent.id);
    let queued = f.queued_child(&f.parent.id, "note");
    let no_store = Mutex::new(None);

    let cascade =
        stop_session_and_children(&f.registry, &no_store, f.app.handle(), &f.parent.id).unwrap();

    assert!(cascade.is_none());
    assert!(turn.token().is_cancelled());
    assert_eq!(f.row(&queued.id).status, SessionStatus::Queued);
}

/// A Stop of `session_id` with the task that cancels its repo sessions
/// not yet run: the session itself is stopped, and for a registered turn
/// the row is written as the turn's runner writes it, and the turn is
/// over. This is where a delete finds the session when it outruns the
/// task.
fn stop_without_the_task(f: &Fixture, session_id: &str, turn: Option<ExternalSessionRegistration>) {
    let slot = Mutex::new(Some(Arc::clone(&f.store)));
    assert!(
        super::super::stop_live_session(&f.registry, &slot, f.app.handle(), session_id).unwrap()
    );
    if let Some(turn) = turn {
        assert!(turn.token().is_cancelled());
        assert!(f
            .store
            .transition_from_running(
                session_id,
                SessionStatus::Cancelled,
                None,
                Some(&CompletionReason::Interrupted),
            )
            .unwrap());
        drop(turn);
    }
    let row = f.row(session_id);
    assert_eq!(row.status, SessionStatus::Cancelled);
    assert_eq!(row.completion_reason, Some(CompletionReason::Interrupted));
}

fn delete(f: &Fixture, session_id: &str) {
    super::super::delete_session_impl(&f.registry, &f.store, f.app.handle(), session_id)
        .expect("the delete");
    assert!(f.store.get_session(session_id).unwrap().is_none());
}

/// The window stops a session and then deletes it, and the Stop returns
/// before its task has read the list of children. A delete that gets
/// there first takes the parent's row, and with it the link the task
/// finds the children by (`ON DELETE SET NULL`). So the delete cancels
/// them itself, before the row goes, for a session a user's Stop has
/// ended: one whose turn was stopped, and one stopped with no runner.
#[test]
fn a_delete_that_outruns_the_stops_task_cancels_the_children_itself() {
    for registered in [true, false] {
        let f = Fixture::new();
        let turn = registered.then(|| f.registry.register_external(&f.parent.id));
        let queued = f.queued_child(&f.parent.id, "review");
        let (running, running_turn) = f.running_child(&f.parent.id, "commit");
        let paused = f.paused_child(&f.parent.id, "note");

        stop_without_the_task(&f, &f.parent.id, turn);
        // Nothing has been cancelled yet: the task has not run.
        assert_eq!(f.row(&queued.id).status, SessionStatus::Queued);
        assert!(!running_turn.token().is_cancelled());

        delete(&f, &f.parent.id);

        f.assert_cancelled(&queued.id);
        f.assert_cancelled(&paused.id);
        f.assert_turn_cancelled(&running.id, &running_turn);
        // The link is gone with the row, which is why the delete could
        // not leave this to the task: the task now finds nothing.
        assert_eq!(f.row(&queued.id).parent_session_id, None);
        assert_eq!(
            cancel_children_of_stopped_session(&f.store, &f.registry, f.app.handle(), &f.parent.id),
            0,
            "registered: {registered}"
        );
    }
}

/// A delete with no Stop before it is the Stop: of a project session with
/// a turn running, which the delete's own cancel stops, and of one whose
/// row has not ended and has no turn, queued or paused. Each cancels the
/// repo sessions the session started.
#[test]
fn deleting_a_live_project_session_cancels_its_children() {
    type Park = fn(&Fixture) -> (Session, Option<ExternalSessionRegistration>);
    let cases: [(&str, Park); 4] = [
        ("running, registered", |f| {
            let parent = f.another_parent();
            let turn = f.registry.register_external(&parent.id);
            (parent, Some(turn))
        }),
        ("running, unregistered", |f| (f.another_parent(), None)),
        ("queued", |f| {
            let parent = Session::new_queued("queued project session");
            f.store.create_session(&parent).unwrap();
            (parent, None)
        }),
        ("paused", |f| {
            let parent = f.another_parent();
            assert!(f
                .store
                .transition_running_to_rate_limited(&parent.id, Some("rate limit"), None, None)
                .unwrap());
            (parent, None)
        }),
    ];
    for (case, park) in cases {
        let f = Fixture::new();
        let (parent, turn) = park(&f);
        let queued = f.queued_child(&parent.id, "note");
        let (running, running_turn) = f.running_child(&parent.id, "commit");
        // Another project session's repo session, which is not this one's.
        let others = f.queued_child(&f.parent.id, "commit");

        delete(&f, &parent.id);

        if let Some(turn) = &turn {
            assert!(turn.token().is_cancelled(), "{case}");
        }
        f.assert_cancelled(&queued.id);
        f.assert_turn_cancelled(&running.id, &running_turn);
        assert_eq!(f.row(&others.id).status, SessionStatus::Queued, "{case}");
    }
}

/// A project session that ended by itself keeps its repo sessions through
/// its delete, as it keeps them otherwise: it left them running on
/// purpose. So does one a quit ended. The delete clears their link to it
/// and touches nothing else of theirs.
#[test]
fn deleting_a_project_session_that_ended_by_itself_leaves_its_children() {
    let endings = [
        (SessionStatus::Completed, CompletionReason::TurnComplete),
        (SessionStatus::Error, CompletionReason::Unknown),
        (SessionStatus::Cancelled, CompletionReason::AppQuit),
    ];
    for (status, reason) in endings {
        let f = Fixture::new();
        let queued = f.queued_child(&f.parent.id, "note");
        let (running, running_turn) = f.running_child(&f.parent.id, "commit");
        let paused = f.paused_child(&f.parent.id, "commit");
        let error = (status == SessionStatus::Error).then_some("the agent exited");
        assert!(f
            .store
            .transition_from_running(&f.parent.id, status, error, Some(&reason))
            .unwrap());

        delete(&f, &f.parent.id);

        for (child, was) in [
            (&queued, SessionStatus::Queued),
            (&running, SessionStatus::Running),
            (&paused, SessionStatus::Paused),
        ] {
            let row = f.row(&child.id);
            assert_eq!(row.status, was, "{reason:?}: {}", child.prompt);
            assert_eq!(row.parent_session_id, None);
            assert!(f.events_for(&child.id).is_empty());
        }
        assert!(!running_turn.token().is_cancelled(), "{reason:?}");
        assert!(f.kicker.kicked().is_empty(), "{reason:?}");
    }
}

/// What a delete takes for a user's Stop of the session it is deleting:
/// a turn its own cancel stopped, a row that had not ended, or a row a
/// Stop has ended (`cancelled`, `interrupted`). Nothing else, and nothing
/// at all for a row that is not there.
#[test]
fn a_delete_cascades_for_a_session_the_user_stopped_and_no_other() {
    let row = |status: SessionStatus, reason: Option<CompletionReason>| {
        let mut session = Session::new_queued("project session");
        session.status = status;
        session.completion_reason = reason;
        session
    };
    let cases = [
        (SessionStatus::Queued, None, true),
        (SessionStatus::Running, None, true),
        (SessionStatus::Disconnected, None, true),
        (
            SessionStatus::Paused,
            Some(CompletionReason::RateLimited),
            true,
        ),
        (
            SessionStatus::Cancelled,
            Some(CompletionReason::Interrupted),
            true,
        ),
        (
            SessionStatus::Cancelled,
            Some(CompletionReason::AppQuit),
            false,
        ),
        (
            SessionStatus::Cancelled,
            Some(CompletionReason::ProjectSessionInterrupted),
            false,
        ),
        (SessionStatus::Cancelled, None, false),
        (
            SessionStatus::Completed,
            Some(CompletionReason::TurnComplete),
            false,
        ),
        (SessionStatus::Error, Some(CompletionReason::Unknown), false),
    ];
    for (status, reason, stopped) in cases {
        let session = row(status.clone(), reason.clone());
        assert_eq!(
            deleted_session_was_stopped(Some(&session), false),
            stopped,
            "{status:?} {reason:?}"
        );
        // A turn the delete's own cancel stopped is a Stop whatever the
        // row read a moment before.
        assert!(deleted_session_was_stopped(Some(&session), true));
    }
    assert!(!deleted_session_was_stopped(None, false));
    assert!(deleted_session_was_stopped(None, true));
}
