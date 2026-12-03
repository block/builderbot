//! Query plans for the reads that find a commit or a review by its session:
//! all of them go through `idx_commits_session` and `idx_reviews_session`
//! (migration 0059), and the child-session read builds no index of its own.
//!
//! Before 0059 the child-session statement joined `commits` and `reviews`
//! on a column neither indexed, so SQLite read each table and built an
//! automatic index over it every time the statement found a child.
//!
//! As in `session_status_sql_tests.rs`, the plans are read from a store with
//! no statistics table, which is the planner a real store has.

use std::path::Path;

use rusqlite::{params, params_from_iter, Connection};

use super::child_sessions::active_children_sql;
use super::commits::COMMIT_BY_SESSION_SQL;
use super::id_lists::IDS_PER_STATEMENT;
use super::models::*;
use super::note_session_index_tests::{query_plan_with_triggers, scans, trigger_plan};
use super::reviews::REVIEW_BY_SESSION_SQL;
use super::session_status_sql_tests::query_plan;
use super::tests::{child_session, child_session_fixture};
use super::Store;

/// The artifact joins of the child-session statement, by the alias the
/// statement gives each table, and the index each has to search.
const ARTIFACT_JOINS: [(&str, &str); 3] = [
    ("c", "idx_commits_session"),
    ("n", "idx_notes_session"),
    ("r", "idx_reviews_session"),
];

/// How many parents the child-session statement is planned for: the
/// one-parent read, a notes list's few, and the most one statement is given.
/// SQLite plans an `IN` list of one as an equality and may reach `sessions`
/// another way for a longer list, so each is its own plan.
const PARENT_COUNTS: [usize; 3] = [1, 6, IDS_PER_STATEMENT];

/// The plan of the child-session statement for `parents` parent ids.
fn child_sessions_plan(conn: &Connection, parents: usize) -> String {
    let ids: Vec<String> = (0..parents).map(|n| format!("parent-{n}")).collect();
    let sql = format!("EXPLAIN QUERY PLAN {}", active_children_sql(parents));
    let plan: Vec<String> = conn
        .prepare(&sql)
        .unwrap()
        .query_map(params_from_iter(ids.iter()), |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    plan.join("\n")
}

/// Whether `plan` builds an index for the statement's own use.
fn builds_an_index(plan: &str) -> bool {
    plan.contains("AUTOMATIC")
}

/// Whether `plan` reaches `table` (or its alias) by searching `index` on
/// `session_id`, and never by reading it from end to end.
fn searches_by_session(plan: &str, table: &str, index: &str) -> bool {
    plan.contains(&format!(
        "SEARCH {table} USING INDEX {index} (session_id=?)"
    )) && !scans(plan, table)
}

/// The child-session read, for one parent and for many, must find each
/// child's commit, note and review through that table's session index and
/// build no index of its own.
pub(super) fn assert_child_session_reads_use_the_session_indexes(conn: &Connection) {
    for parents in PARENT_COUNTS {
        let plan = child_sessions_plan(conn, parents);
        assert!(!builds_an_index(&plan), "{parents} parents: {plan}");
        for (table, index) in ARTIFACT_JOINS {
            assert!(
                searches_by_session(&plan, table, index),
                "{parents} parents, {table}: {plan}"
            );
        }
    }
}

/// The lookups of a commit and of a review by session, and each
/// artifact-delete trigger's question of both tables, must search the two
/// session indexes.
pub(super) fn assert_artifact_session_reads_use_the_index(conn: &Connection) {
    for (name, sql, table, index) in [
        (
            "get_commit_by_session",
            COMMIT_BY_SESSION_SQL,
            "commits",
            "idx_commits_session",
        ),
        (
            "get_review_by_session",
            REVIEW_BY_SESSION_SQL,
            "reviews",
            "idx_reviews_session",
        ),
    ] {
        let plan = query_plan(conn, sql, params!["session"]);
        assert!(searches_by_session(&plan, table, index), "{name}: {plan}");
    }

    // Deleting any of the five artifacts fires that table's
    // `trg_cleanup_session_after_*_delete`, which asks `commits` and
    // `reviews` whether the session has another artifact. It only asks
    // whether a row exists, so the index answers alone.
    for (table, trigger) in [
        ("commits", "trg_cleanup_session_after_commit_delete"),
        ("notes", "trg_cleanup_session_after_note_delete"),
        ("reviews", "trg_cleanup_session_after_review_delete"),
        (
            "project_notes",
            "trg_cleanup_session_after_project_note_delete",
        ),
        ("images", "trg_cleanup_session_after_image_delete"),
    ] {
        let plan = query_plan_with_triggers(
            conn,
            &format!("DELETE FROM {table} WHERE id = ?1"),
            params!["artifact"],
        );
        let plan = trigger_plan(&plan, trigger);
        for (asked, index) in [
            ("commits", "idx_commits_session"),
            ("reviews", "idx_reviews_session"),
        ] {
            assert!(
                plan.contains(&format!(
                    "SEARCH {asked} USING COVERING INDEX {index} (session_id=?)"
                )),
                "{trigger}: {plan}"
            );
            assert!(!scans(&plan, asked), "{trigger}: {plan}");
        }
    }
}

#[test]
fn test_child_session_reads_use_the_session_indexes_and_build_none() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    assert_child_session_reads_use_the_session_indexes(&conn);
}

#[test]
fn test_commit_and_review_session_reads_and_delete_triggers_use_the_session_indexes() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    assert_artifact_session_reads_use_the_index(&conn);
}

/// The check above can fail. Without either index the statement goes back
/// to building one over that table each time it runs, whether it is asked
/// about one parent or many, and the check says so.
#[test]
fn test_a_child_session_read_without_an_index_is_seen_to_build_one() {
    for (index, table) in [("idx_commits_session", "c"), ("idx_reviews_session", "r")] {
        let store = Store::in_memory().unwrap();
        let conn = store.conn.lock().unwrap();
        conn.execute_batch(&format!("DROP INDEX {index};")).unwrap();
        for parents in PARENT_COUNTS {
            let plan = child_sessions_plan(&conn, parents);
            assert!(builds_an_index(&plan), "{index}, {parents} parents: {plan}");
            assert!(
                plan.contains(&format!(
                    "SEARCH {table} USING AUTOMATIC COVERING INDEX (session_id=?)"
                )),
                "{index}, {parents} parents: {plan}"
            );
            assert!(
                !searches_by_session(&plan, table, index),
                "{index}, {parents} parents: {plan}"
            );
        }
    }
}

/// How many entries `index` holds for `session_id`.
fn entries(store: &Store, table: &str, index: &str, session_id: &str) -> i64 {
    let conn = store.conn.lock().unwrap();
    conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} INDEXED BY {index} WHERE session_id = ?1"),
        params![session_id],
        |row| row.get(0),
    )
    .unwrap()
}

/// The lookups find the one row for their session among others, and a
/// session with neither a commit nor a review finds nothing.
#[test]
fn test_commit_and_review_are_found_by_their_session() {
    let store = Store::in_memory().unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let session = |prompt: &str| {
        let session = Session::new_running(prompt, Path::new("/tmp"));
        store.create_session(&session).unwrap();
        session
    };

    let mut commits = Vec::new();
    let mut reviews = Vec::new();
    for i in 0..5 {
        let commit_session = session("commit");
        let commit = Commit::new_pending(&branch.id).with_session(&commit_session.id);
        store.create_commit(&commit).unwrap();
        commits.push((commit_session, commit));

        let review_session = session("review");
        let review = Review::new(&branch.id, &format!("sha{i}"), ReviewScope::Commit)
            .with_session(&review_session.id);
        store.create_review(&review).unwrap();
        reviews.push((review_session, review));
    }
    // Rows no session wrote sit in the index under NULL and match nothing.
    store
        .create_commit(&Commit::new_with_sha(&branch.id, "abc123"))
        .unwrap();
    store
        .create_review(&Review::new(&branch.id, "abc123", ReviewScope::Commit))
        .unwrap();

    for (commit_session, commit) in &commits {
        let found = store.get_commit_by_session(&commit_session.id).unwrap();
        assert_eq!(found.map(|found| found.id), Some(commit.id.clone()));
        assert!(store
            .get_review_by_session(&commit_session.id)
            .unwrap()
            .is_none());
    }
    for (review_session, review) in &reviews {
        let found = store.get_review_by_session(&review_session.id).unwrap();
        assert_eq!(found.map(|found| found.id), Some(review.id.clone()));
        assert!(store
            .get_commit_by_session(&review_session.id)
            .unwrap()
            .is_none());
    }
    let neither = session("neither");
    assert!(store.get_commit_by_session(&neither.id).unwrap().is_none());
    assert!(store.get_review_by_session(&neither.id).unwrap().is_none());
}

/// The child-session read no longer looks through `commits` and `reviews`
/// itself, so what it lists is what their indexes hold. A child is listed
/// from the write that gives it its artifact, a commit that lands keeps its
/// entry, and a pending commit that is deleted takes its entry and the
/// child's badge with it.
#[test]
fn test_child_sessions_follow_their_artifacts_as_they_are_written_and_deleted() {
    let store = Store::in_memory().unwrap();
    let (_project, branch, _repo, parent) = child_session_fixture(&store);
    let listed = |store: &Store| -> Vec<(String, String)> {
        store
            .list_active_child_sessions(&parent.id)
            .unwrap()
            .into_iter()
            .map(|child| (child.session_id, child.session_type))
            .collect()
    };
    let batched = |store: &Store| -> Vec<(String, String)> {
        store
            .list_active_child_sessions_by_parent(std::slice::from_ref(&parent.id))
            .unwrap()
            .remove(&parent.id)
            .unwrap_or_default()
            .into_iter()
            .map(|child| (child.session_id, child.session_type))
            .collect()
    };

    // A child with no artifact yet has no entry in any index and no badge.
    // Stamped as `child_session` stamps the others, so start order is the
    // order they were created in.
    let mut bare = Session::new_queued("commit").with_parent_session(&parent.id);
    bare.created_at = 1_000;
    store.create_session(&bare).unwrap();
    assert_eq!(
        entries(&store, "commits", "idx_commits_session", &bare.id),
        0
    );
    assert_eq!(listed(&store), vec![]);

    // The write that gives it a pending commit lists it.
    let commit = Commit::new_pending(&branch.id).with_session(&bare.id);
    store.create_commit(&commit).unwrap();
    let review_child = child_session(&store, &parent.id, &branch.id, "review");
    assert_eq!(
        entries(&store, "commits", "idx_commits_session", &bare.id),
        1
    );
    assert_eq!(
        entries(&store, "reviews", "idx_reviews_session", &review_child.id),
        1
    );
    let both = vec![
        (bare.id.clone(), "commit".to_string()),
        (review_child.id.clone(), "review".to_string()),
    ];
    assert_eq!(listed(&store), both);
    assert_eq!(batched(&store), both);

    // Landing the commit rewrites the row, not its entry.
    store.update_commit_sha(&commit.id, "abc123").unwrap();
    assert_eq!(
        entries(&store, "commits", "idx_commits_session", &bare.id),
        1
    );
    assert_eq!(listed(&store), both);

    // A second child's pending commit is deleted while it is still queued:
    // its entry goes, and the child with it.
    let dropped = child_session(&store, &parent.id, &branch.id, "commit");
    assert_eq!(listed(&store).len(), 3);
    assert!(store
        .delete_pending_commit_for_session(&dropped.id)
        .unwrap());
    assert_eq!(
        entries(&store, "commits", "idx_commits_session", &dropped.id),
        0
    );
    assert_eq!(listed(&store), both);

    // Deleting the review takes its entry with it.
    let review = store
        .get_review_by_session(&review_child.id)
        .unwrap()
        .unwrap();
    store.delete_review(&review.id).unwrap();
    assert_eq!(
        entries(&store, "reviews", "idx_reviews_session", &review_child.id),
        0
    );
    let commit_only = vec![(bare.id.clone(), "commit".to_string())];
    assert_eq!(listed(&store), commit_only);
    assert_eq!(batched(&store), commit_only);
}

/// The cleanup trigger reads the indexes as part of a delete, so they have
/// to be current within the statement: a finished session goes with its
/// last artifact, and stays while it still has a commit or a review.
#[test]
fn test_deleting_a_commit_or_review_removes_its_session_only_when_neither_is_left() {
    let store = Store::in_memory().unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let finished_session = || {
        let session = Session::new_running("write a commit", Path::new("/tmp"));
        store.create_session(&session).unwrap();
        store
            .update_session_status(&session.id, SessionStatus::Completed, None, None)
            .unwrap();
        session
    };

    let only_commit = finished_session();
    let commit = Commit::new_pending(&branch.id).with_session(&only_commit.id);
    store.create_commit(&commit).unwrap();
    store.delete_commit(&commit.id).unwrap();
    assert!(store.get_session(&only_commit.id).unwrap().is_none());

    for commit_first in [true, false] {
        let both = finished_session();
        let commit = Commit::new_pending(&branch.id).with_session(&both.id);
        store.create_commit(&commit).unwrap();
        let review = Review::new(&branch.id, "abc123", ReviewScope::Commit).with_session(&both.id);
        store.create_review(&review).unwrap();
        if commit_first {
            store.delete_commit(&commit.id).unwrap();
            assert!(store.get_session(&both.id).unwrap().is_some());
            store.delete_review(&review.id).unwrap();
        } else {
            store.delete_review(&review.id).unwrap();
            assert!(store.get_session(&both.id).unwrap().is_some());
            store.delete_commit(&commit.id).unwrap();
        }
        assert!(store.get_session(&both.id).unwrap().is_none());
    }
}
