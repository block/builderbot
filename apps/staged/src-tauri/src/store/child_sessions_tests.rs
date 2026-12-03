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
