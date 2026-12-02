//! The mark the independent commit session writers leave on the session
//! feed (`independent_sessions.rs`), and the once-only authored message the
//! landing writes.
//!
//! The session stream sends a session's row only when the feed says it was
//! written. A phase write that left no mark would change the row under an
//! open pane without the pane hearing of it: the phase decides what the
//! pane offers (Resume, Retry integration, Start in parallel).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use super::models::*;
use super::session_feed_tests::{assert_marked, assert_unmarked, session_row, store_with_feed};
use super::{SessionDirty, SessionFeed, Store};

const BASE: &str = "1111111111111111111111111111111111111111";
const NEW_BASE: &str = "2222222222222222222222222222222222222222";
const LANDED: &str = "3333333333333333333333333333333333333333";
/// The directory in a side worktree that a claim says its session runs in.
const SIDE_DIR: &str = "/worktrees/projects/project-1/independent/session-1";

struct Fixture {
    store: Store,
    feed: Arc<SessionFeed>,
    branch: Branch,
}

fn fixture() -> Fixture {
    let (store, feed) = store_with_feed();
    let project = Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    feed.drain();
    Fixture {
        store,
        feed,
        branch,
    }
}

impl Fixture {
    /// An independent session implementing in its side worktree, with the
    /// feed drained of what its setup marked.
    fn implementing(&self) -> Session {
        let session = Session::new_running("work", Path::new("/tmp/side"))
            .with_branch(&self.branch.id)
            .with_agent("agent-1")
            .as_independent();
        self.store.create_session(&session).unwrap();
        self.feed.drain();
        session
    }

    /// End a running row by the ordinary status write, and drain its mark.
    fn end(&self, session: &Session, status: SessionStatus, reason: CompletionReason) {
        assert!(self
            .store
            .transition_from_running(&session.id, status, None, Some(&reason))
            .unwrap());
        self.feed.drain();
    }

    /// Give `session` the commit row a landed session has: one with a SHA.
    fn land_commit(&self, session: &Session, sha: &str) {
        self.store
            .create_commit(&Commit::new_with_sha(&self.branch.id, sha).with_session(&session.id))
            .unwrap();
        self.feed.drain();
    }

    /// A landed session whose restart was claimed and then stopped before
    /// its new worktree was ready.
    fn stopped_restart(&self, sha: &str) -> Session {
        let session = self.implementing();
        let store = &self.store;
        assert!(store
            .park_independent_session_for_integration(&session.id)
            .unwrap());
        assert!(store
            .claim_independent_session_for_integration(&session.id)
            .unwrap());
        assert!(store
            .mark_independent_session_integrated(&session.id)
            .unwrap());
        self.end(
            &session,
            SessionStatus::Completed,
            CompletionReason::TurnComplete,
        );
        self.land_commit(&session, sha);
        assert!(store
            .claim_independent_session_restart(&session.id)
            .unwrap());
        self.end(
            &session,
            SessionStatus::Cancelled,
            CompletionReason::Interrupted,
        );
        session
    }
}

/// Every write of a session's life, in the order a session meets them: each
/// one that lands marks the row, the base commit included.
#[test]
fn each_write_of_a_sessions_life_marks_the_session() {
    let f = fixture();
    let (store, feed) = (&f.store, &f.feed);
    let session = f.implementing();
    let id = session.id.as_str();

    assert!(store.set_session_independent_base_sha(id, BASE).unwrap());
    assert_marked(feed, &session, session_row());

    assert!(store.park_independent_session_for_integration(id).unwrap());
    assert_marked(feed, &session, session_row());

    assert!(store.claim_independent_session_for_integration(id).unwrap());
    assert_marked(feed, &session, session_row());

    // A pause cuts the integration short, and the pause clears.
    assert!(store
        .return_independent_session_to_awaiting_integration(id)
        .unwrap());
    assert_marked(feed, &session, session_row());
    f.end(
        &session,
        SessionStatus::Paused,
        CompletionReason::RateLimited,
    );
    assert!(store
        .requeue_paused_independent_session_for_integration(id)
        .unwrap());
    assert_marked(feed, &session, session_row());

    // A Stop while it integrates again, and a Retry integration.
    assert!(store.claim_independent_session_for_integration(id).unwrap());
    feed.drain();
    f.end(
        &session,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    assert!(store
        .requeue_independent_session_for_integration(id)
        .unwrap());
    assert_marked(feed, &session, session_row());

    assert!(store.claim_independent_session_for_integration(id).unwrap());
    feed.drain();
    assert!(store.mark_independent_session_integrated(id).unwrap());
    assert_marked(feed, &session, session_row());
    f.end(
        &session,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );
    f.land_commit(&session, LANDED);

    // A Continue goes round again, and its turn leaves nothing to land.
    assert!(store.claim_independent_session_restart(id).unwrap());
    assert_marked(feed, &session, session_row());

    assert!(store
        .finish_independent_session_restart(id, NEW_BASE)
        .unwrap());
    assert_marked(feed, &session, session_row());

    assert!(store.return_independent_session_to_integrated(id).unwrap());
    assert_marked(feed, &session, session_row());
    f.end(
        &session,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );

    // Another Continue, stopped before its worktree is ready.
    assert!(store.claim_independent_session_restart(id).unwrap());
    feed.drain();
    f.end(
        &session,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    assert!(store.abandon_independent_session_restart(id).unwrap());
    assert_marked(feed, &session, session_row());
}

#[test]
fn converting_a_queued_serial_session_marks_the_session() {
    let f = fixture();
    let session = Session::new_queued("work").with_branch(&f.branch.id);
    f.store.create_session(&session).unwrap();
    f.feed.drain();

    // Read with another agent id: the row is not the one the caller judged.
    assert!(!f
        .store
        .claim_queued_session_as_independent(&session.id, Some("agent-9"), "claude", SIDE_DIR)
        .unwrap());
    assert_unmarked(&f.feed);

    assert!(f
        .store
        .claim_queued_session_as_independent(&session.id, None, "claude", SIDE_DIR)
        .unwrap());
    assert_marked(&f.feed, &session, session_row());
}

/// The claim of a queued implementation writes the status and where the
/// session will run, both of which a pane reads off the row.
#[test]
fn claiming_a_queued_implementation_marks_the_session() {
    let f = fixture();
    let session = Session::new_queued("work")
        .with_branch(&f.branch.id)
        .as_independent();
    f.store.create_session(&session).unwrap();
    f.feed.drain();

    assert!(f
        .store
        .claim_queued_implementation(&session.id, SIDE_DIR)
        .unwrap());
    assert_marked(&f.feed, &session, session_row());

    // A second claim finds the row `running` and writes nothing.
    assert!(!f
        .store
        .claim_queued_implementation(&session.id, SIDE_DIR)
        .unwrap());
    assert_unmarked(&f.feed);
}

/// Each write is a compare-and-set. One that is refused wrote nothing, so
/// it marks nothing: a serial session is in no phase and matches none.
#[test]
fn a_phase_write_that_is_refused_marks_nothing() {
    let f = fixture();
    let store = &f.store;
    let session = Session::new_running("work", Path::new("/tmp/main"))
        .with_branch(&f.branch.id)
        .with_agent("agent-1");
    store.create_session(&session).unwrap();
    f.feed.drain();
    let id = session.id.as_str();

    assert!(!store.set_session_independent_base_sha(id, BASE).unwrap());
    assert!(!store
        .claim_queued_session_as_independent(id, Some("agent-1"), "claude", SIDE_DIR)
        .unwrap());
    assert!(!store.claim_queued_implementation(id, SIDE_DIR).unwrap());
    assert!(!store.park_independent_session_for_integration(id).unwrap());
    assert!(!store.claim_independent_session_for_integration(id).unwrap());
    assert!(!store.mark_independent_session_integrated(id).unwrap());
    assert!(!store
        .return_independent_session_to_awaiting_integration(id)
        .unwrap());
    assert!(!store
        .requeue_independent_session_for_integration(id)
        .unwrap());
    assert!(!store
        .requeue_paused_independent_session_for_integration(id)
        .unwrap());
    assert!(!store.claim_independent_session_restart(id).unwrap());
    assert!(!store
        .finish_independent_session_restart(id, NEW_BASE)
        .unwrap());
    assert!(!store.abandon_independent_session_restart(id).unwrap());
    assert!(!store.return_independent_session_to_integrated(id).unwrap());
    assert!(store
        .abandon_interrupted_independent_session_restarts()
        .unwrap()
        .is_empty());

    assert_unmarked(&f.feed);
}

/// The launch pass writes many rows in one statement, and marks each one it
/// put back and no other.
#[test]
fn the_launch_pass_marks_every_restart_it_puts_back() {
    let f = fixture();
    let first = f.stopped_restart(LANDED);
    let second = f.stopped_restart("5555555555555555555555555555555555555555");
    f.implementing();

    let mut put_back = f
        .store
        .abandon_interrupted_independent_session_restarts()
        .unwrap();
    put_back.sort();
    let mut expected = vec![first.id.clone(), second.id.clone()];
    expected.sort();
    assert_eq!(put_back, expected);

    assert_eq!(
        f.feed.drain(),
        HashMap::from([(first.id, session_row()), (second.id, session_row())])
    );
}

/// The note a landing leaves is written at most once, and marked when it is
/// written: the repeat inserts no row and marks none.
#[test]
fn add_authored_session_message_once_marks_the_row_it_inserts() {
    let f = fixture();
    let session = f.implementing();

    let id = f
        .store
        .add_authored_session_message_once(
            &session.id,
            MessageRole::Assistant,
            "Landed.",
            super::KEPT_WORK_NOTE_EVENT,
        )
        .unwrap()
        .expect("the first write inserts the row");
    assert_marked(
        &f.feed,
        &session,
        SessionDirty {
            rows: BTreeSet::from([id]),
            ..Default::default()
        },
    );

    assert_eq!(
        f.store
            .add_authored_session_message_once(
                &session.id,
                MessageRole::Assistant,
                "Landed.",
                super::KEPT_WORK_NOTE_EVENT,
            )
            .unwrap(),
        None
    );
    assert_unmarked(&f.feed);
}
