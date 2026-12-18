//! The in-flight children of many parents, read at once: the answer is the
//! one-parent read's for each parent, and the whole of it comes from one
//! reader.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use super::id_lists::IDS_PER_STATEMENT;
use super::models::*;
use super::tests::{child_session, child_session_fixture};
use super::Store;

fn another_parent(store: &Store, prompt: &str) -> Session {
    let parent = Session::new_running(prompt, Path::new("/tmp"));
    store.create_session(&parent).unwrap();
    parent
}

fn end(store: &Store, session_id: &str) {
    store.transition_queued_to_running(session_id).unwrap();
    assert!(store
        .transition_from_running(
            session_id,
            SessionStatus::Completed,
            None,
            Some(&CompletionReason::TurnComplete),
        )
        .unwrap());
}

/// What the one-parent read answers for each of `parents`, as a client
/// receives it, leaving out the parents with nothing in flight.
fn one_parent_at_a_time(store: &Store, parents: &[String]) -> BTreeMap<String, Value> {
    parents
        .iter()
        .filter_map(|parent| {
            let children = store.list_active_child_sessions(parent).unwrap();
            (!children.is_empty())
                .then(|| (parent.clone(), serde_json::to_value(children).unwrap()))
        })
        .collect()
}

/// The many-parent read, as a client receives it.
fn all_at_once(store: &Store, parents: &[String]) -> BTreeMap<String, Value> {
    store
        .list_active_child_sessions_by_parent(parents)
        .unwrap()
        .into_iter()
        .map(|(parent, children)| (parent, serde_json::to_value(children).unwrap()))
        .collect()
}

fn session_ids(children: &Value) -> Vec<&str> {
    children
        .as_array()
        .unwrap()
        .iter()
        .map(|child| child["sessionId"].as_str().unwrap())
        .collect()
}

#[test]
fn each_parent_is_answered_as_the_one_parent_read_answers_it() {
    let store = Store::in_memory().unwrap();
    let (_project, branch, _repo, busy) = child_session_fixture(&store);
    let other = another_parent(&store, "another project session");
    let finished = another_parent(&store, "its children have ended");
    let childless = another_parent(&store, "started nothing");

    // Started in turn by the two parents, so one parent's rows are not
    // next to each other in start order.
    let first = child_session(&store, &busy.id, &branch.id, "commit");
    let theirs = child_session(&store, &other.id, &branch.id, "note");
    let second = child_session(&store, &busy.id, &branch.id, "note");
    let third = child_session(&store, &busy.id, &branch.id, "review");
    store.transition_queued_to_running(&first.id).unwrap();
    end(
        &store,
        &child_session(&store, &finished.id, &branch.id, "note").id,
    );
    // Has a child in flight, and is not asked about.
    let unasked = another_parent(&store, "not asked about");
    child_session(&store, &unasked.id, &branch.id, "commit");

    let asked = vec![
        childless.id.clone(),
        other.id.clone(),
        "no-such-session".to_string(),
        busy.id.clone(),
        finished.id.clone(),
    ];
    let answered = all_at_once(&store, &asked);

    assert_eq!(answered, one_parent_at_a_time(&store, &asked));
    // Only the parents with a child in flight, each in start order.
    assert_eq!(
        answered.keys().collect::<Vec<_>>(),
        BTreeMap::from([(&busy.id, ()), (&other.id, ())])
            .into_keys()
            .collect::<Vec<_>>()
    );
    assert_eq!(
        session_ids(&answered[&busy.id]),
        vec![first.id.as_str(), second.id.as_str(), third.id.as_str()]
    );
    assert_eq!(session_ids(&answered[&other.id]), vec![theirs.id.as_str()]);
    assert_eq!(answered[&busy.id][0]["status"], "running");
    assert_eq!(answered[&busy.id][1]["status"], "queued");
}

#[test]
fn every_parent_is_read_under_one_reader() {
    let store = Store::in_memory().unwrap();
    let (_project, branch, _repo, first) = child_session_fixture(&store);
    let mut parents = vec![first.id.clone()];
    for n in 0..5 {
        parents.push(another_parent(&store, &format!("parent {n}")).id);
    }
    for parent in &parents {
        child_session(&store, parent, &branch.id, "commit");
    }

    let watcher = store.watch_calls();
    let answered = store
        .list_active_child_sessions_by_parent(&parents)
        .unwrap();
    let at_once = watcher.calls();
    for parent in &parents {
        store.list_active_child_sessions(parent).unwrap();
    }
    let one_at_a_time = watcher.calls();

    assert_eq!(answered.len(), parents.len());
    assert_eq!(at_once.len(), 1, "{at_once:?}");
    assert!(!at_once[0].write, "{at_once:?}");
    assert!(
        at_once[0].at.contains("store/child_sessions.rs"),
        "{at_once:?}"
    );
    // What the list cost before: a reader per parent.
    assert_eq!(one_at_a_time.len(), parents.len(), "{one_at_a_time:?}");
}

#[test]
fn asking_about_no_parent_takes_no_connection() {
    let store = Store::in_memory().unwrap();
    let watcher = store.watch_calls();

    assert!(store
        .list_active_child_sessions_by_parent(&[])
        .unwrap()
        .is_empty());

    assert_eq!(watcher.calls(), vec![]);
}

#[test]
fn a_parent_named_twice_lists_its_children_once() {
    let store = Store::in_memory().unwrap();
    let (_project, branch, _repo, parent) = child_session_fixture(&store);
    let child = child_session(&store, &parent.id, &branch.id, "note");

    let asked = vec![parent.id.clone(), parent.id.clone()];
    let answered = all_at_once(&store, &asked);

    assert_eq!(session_ids(&answered[&parent.id]), vec![child.id.as_str()]);
}

/// More parents than one statement is given are read in several, on the
/// reader the first one took.
#[test]
fn more_parents_than_one_statement_takes_are_still_one_reader() {
    let store = Store::in_memory().unwrap();
    let (_project, branch, _repo, first) = child_session_fixture(&store);
    let last = another_parent(&store, "the last one asked about");
    let first_child = child_session(&store, &first.id, &branch.id, "commit");
    let last_child = child_session(&store, &last.id, &branch.id, "review");

    let mut asked = vec![first.id.clone()];
    asked.extend((0..IDS_PER_STATEMENT * 2).map(|n| format!("no-such-session-{n}")));
    asked.push(last.id.clone());

    let watcher = store.watch_calls();
    let answered = all_at_once(&store, &asked);
    let calls = watcher.calls();

    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(answered.len(), 2);
    assert_eq!(
        session_ids(&answered[&first.id]),
        vec![first_child.id.as_str()]
    );
    assert_eq!(
        session_ids(&answered[&last.id]),
        vec![last_child.id.as_str()]
    );
}

// ---------------------------------------------------------------------------
// The children a Stop of their parent cancels
// ---------------------------------------------------------------------------

/// A repo session as `start_repo_session` writes it: queued on its branch,
/// with its parent, and with no artifact made for it here.
fn repo_child(store: &Store, parent_id: &str, branch_id: &str, prompt: &str) -> Session {
    let session = Session::new_queued(prompt)
        .with_branch(branch_id)
        .with_parent_session(parent_id);
    store.create_session(&session).unwrap();
    session
}

fn status_of(store: &Store, session_id: &str) -> SessionStatus {
    store.get_session(session_id).unwrap().unwrap().status
}

/// Every status a session has not ended in is one a Stop of the parent has
/// to reach: queued, running, disconnected and paused, and with them the
/// two an independent commit session waits or lands in. The ones that have
/// ended are left out, whichever way they ended.
#[test]
fn the_children_that_have_not_ended_are_listed_and_the_ended_ones_are_not() {
    let store = Store::in_memory().unwrap();
    let (_project, branch, _repo, parent) = child_session_fixture(&store);

    let running = repo_child(&store, &parent.id, &branch.id, "running");
    store.transition_queued_to_running(&running.id).unwrap();

    let disconnected = repo_child(&store, &parent.id, &branch.id, "disconnected");
    store
        .update_session_status(&disconnected.id, SessionStatus::Disconnected, None, None)
        .unwrap();

    let paused = repo_child(&store, &parent.id, &branch.id, "paused");
    store.transition_queued_to_running(&paused.id).unwrap();
    assert!(store
        .transition_running_to_rate_limited(&paused.id, Some("rate limit"), None, None)
        .unwrap());

    // An independent commit session: implementing, then back on the queue
    // to land what it committed, then landing it.
    let independent = |prompt: &str| {
        let session = Session::new_queued(prompt)
            .with_branch(&branch.id)
            .with_parent_session(&parent.id)
            .as_independent();
        store.create_session(&session).unwrap();
        store.transition_queued_to_running(&session.id).unwrap();
        session
    };
    let implementing = independent("implementing");
    let awaiting = independent("awaiting integration");
    assert!(store
        .park_independent_session_for_integration(&awaiting.id)
        .unwrap());
    let integrating = independent("integrating");
    assert!(store
        .park_independent_session_for_integration(&integrating.id)
        .unwrap());
    assert!(store
        .claim_independent_session_for_integration(&integrating.id)
        .unwrap());

    let queued = repo_child(&store, &parent.id, &branch.id, "queued");

    for (prompt, status, reason) in [
        (
            "completed",
            SessionStatus::Completed,
            CompletionReason::TurnComplete,
        ),
        ("failed", SessionStatus::Error, CompletionReason::Unknown),
        (
            "cancelled",
            SessionStatus::Cancelled,
            CompletionReason::Interrupted,
        ),
    ] {
        let ended = repo_child(&store, &parent.id, &branch.id, prompt);
        store.transition_queued_to_running(&ended.id).unwrap();
        assert!(store
            .transition_from_running(&ended.id, status, None, Some(&reason))
            .unwrap());
    }

    assert_eq!(status_of(&store, &awaiting.id), SessionStatus::Queued);
    assert_eq!(status_of(&store, &integrating.id), SessionStatus::Running);
    assert_eq!(
        store
            .list_unended_repo_child_session_ids(&parent.id)
            .unwrap(),
        // The queued ones first, then in the order they were started.
        vec![
            awaiting.id,
            queued.id,
            running.id,
            disconnected.id,
            paused.id,
            implementing.id,
            integrating.id,
        ]
    );
}

/// The list is one parent's repo sessions. A session someone else started
/// on the same branch is not on it, and neither is a Pikchr diagram
/// sub-session, which has the same parent link and belongs to the tool call
/// drawing it. A repo session is on it with or without its artifact, and so
/// is one from before a queued row carried its branch.
#[test]
fn only_the_parents_own_repo_sessions_are_listed() {
    let store = Store::in_memory().unwrap();
    let (_project, branch, _repo, parent) = child_session_fixture(&store);
    let other = another_parent(&store, "another project session");

    // No artifact: its pending commit was deleted without it, say.
    let without_artifact = repo_child(&store, &parent.id, &branch.id, "no artifact");
    // No branch on the row: found through its artifact.
    let before_the_stamp = child_session(&store, &parent.id, &branch.id, "note");
    assert_eq!(
        store
            .get_session(&before_the_stamp.id)
            .unwrap()
            .unwrap()
            .branch_id,
        None
    );

    // Someone else's, on the same branch: another project session's, and
    // the user's own.
    repo_child(&store, &other.id, &branch.id, "another parent's");
    child_session(&store, &other.id, &branch.id, "commit");
    store
        .create_session(&Session::new_queued("the user's").with_branch(&branch.id))
        .unwrap();
    // A diagram sub-session of the same parent.
    store
        .create_session(
            &Session::new_running("diagram", Path::new("/tmp")).with_parent_session(&parent.id),
        )
        .unwrap();

    let mut listed = store
        .list_unended_repo_child_session_ids(&parent.id)
        .unwrap();
    listed.sort();
    let mut expected = vec![without_artifact.id, before_the_stamp.id];
    expected.sort();
    assert_eq!(listed, expected);
    assert!(store
        .list_unended_repo_child_session_ids("no-such-session")
        .unwrap()
        .is_empty());
}

/// A Stop asks this once, off the main thread, and the answer is a handful
/// of rows out of thousands: neither `sessions` nor an artifact table is
/// read from end to end to find them.
#[test]
fn the_children_a_stop_cancels_are_found_without_reading_a_whole_table() {
    use super::child_sessions::unended_repo_children_sql;
    use super::note_session_index_tests::scans;
    use super::session_status_sql_tests::query_plan;

    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    let plan = query_plan(
        &conn,
        unended_repo_children_sql(),
        rusqlite::params!["parent"],
    );
    for table in ["s", "c", "n", "r"] {
        assert!(!scans(&plan, table), "{table} is read whole: {plan}");
    }
    assert!(!plan.contains("AUTOMATIC"), "{plan}");
}
