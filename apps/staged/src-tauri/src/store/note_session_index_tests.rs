//! Query plans for the reads that find a note or project note by its
//! session, and for the triggers that ask whether a session still has one:
//! all of them go through `idx_notes_session` and
//! `idx_project_notes_session` (migration 0056) and none reads either table
//! from end to end.
//!
//! As in `session_status_sql_tests.rs`, the plans are read from a store with
//! no statistics table, which is the planner a real store has.

use std::path::Path;

use rusqlite::config::DbConfig;
use rusqlite::{params, Connection, ToSql};

use super::models::*;
use super::notes::NOTE_BY_SESSION_SQL;
use super::project_notes::PROJECT_NOTE_BY_SESSION_SQL;
use super::session_status_sql::hold_stopped_sessions_awaiting_note_sql;
use super::session_status_sql_tests::query_plan;
use super::Store;

const NOTES_SEARCH: &str = "USING INDEX idx_notes_session (session_id=?)";
const PROJECT_NOTES_SEARCH: &str = "USING INDEX idx_project_notes_session (session_id=?)";
/// The triggers only ask whether a row exists, so the index answers alone.
const NOTES_COVERING_SEARCH: &str =
    "SEARCH notes USING COVERING INDEX idx_notes_session (session_id=?)";
const PROJECT_NOTES_COVERING_SEARCH: &str =
    "SEARCH project_notes USING COVERING INDEX idx_project_notes_session (session_id=?)";

/// Whether any line of `plan` reads `table` (or its alias) from end to end.
/// The table is matched as the line's last word, so `SCAN notes` is not
/// found in `SCAN project_notes`.
pub(super) fn scans(plan: &str, table: &str) -> bool {
    plan.lines().any(|line| {
        line.trim_start_matches(['|', '-', '`', ' '])
            .strip_prefix("SCAN ")
            .is_some_and(|scanned| scanned == table)
    })
}

/// The plan of `sql` with the plans of the triggers it fires, which SQLite
/// leaves out unless asked. The connection is put back as it was.
///
/// A trigger's lines follow a `-- TRIGGER <name>` line. The foreign key
/// actions the statement sets off follow a line with no text, given here as
/// `-- FOREIGN KEY ACTION`.
pub(super) fn query_plan_with_triggers(
    conn: &Connection,
    sql: &str,
    params: &[&dyn ToSql],
) -> String {
    let before = conn
        .db_config(DbConfig::SQLITE_DBCONFIG_TRIGGER_EQP)
        .unwrap();
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRIGGER_EQP, true)
        .unwrap();
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(params, |row| row.get::<_, Option<String>>(3))
        .unwrap()
        .map(|detail| {
            detail
                .unwrap()
                .unwrap_or_else(|| "-- FOREIGN KEY ACTION".to_string())
        })
        .collect();
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRIGGER_EQP, before)
        .unwrap();
    plan.join("\n")
}

/// The lines of `plan` that are `trigger`'s own: from its heading to the
/// next one. Panics if the trigger is not in the plan.
pub(super) fn trigger_plan(plan: &str, trigger: &str) -> String {
    let heading = format!("-- TRIGGER {trigger}");
    let mut lines = plan.lines().skip_while(|line| *line != heading);
    assert!(lines.next().is_some(), "no {trigger} in: {plan}");
    lines
        .take_while(|line| !line.starts_with("-- "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every statement that looks a note or project note up by `session_id`
/// on a timer or under a lock, and each artifact-delete trigger, must search
/// the two session indexes.
pub(super) fn assert_note_session_reads_use_the_index(conn: &Connection) {
    let hold_stopped = CompletionReason::HoldStopped.as_str();
    let assert_searches =
        |name: &str, sql: &str, params: &[&dyn ToSql], searches: &[(&str, &str)]| {
            let plan = query_plan(conn, sql, params);
            for (table, search) in searches {
                assert!(
                    plan.contains(&format!("SEARCH {table} {search}")),
                    "{name}: {plan}"
                );
                assert!(!scans(&plan, table), "{name}: {plan}");
            }
        };
    assert_searches(
        "get_note_by_session",
        NOTE_BY_SESSION_SQL,
        params!["session"],
        &[("notes", NOTES_SEARCH)],
    );
    assert_searches(
        "get_project_note_by_session",
        PROJECT_NOTE_BY_SESSION_SQL,
        params!["session"],
        &[("project_notes", PROJECT_NOTES_SEARCH)],
    );
    assert_searches(
        "get_hold_stopped_sessions_awaiting_note",
        &hold_stopped_sessions_awaiting_note_sql(),
        params![hold_stopped, " (storing)"],
        &[("n", NOTES_SEARCH), ("p", PROJECT_NOTES_SEARCH)],
    );

    // Deleting any of the five artifacts fires that table's
    // `trg_cleanup_session_after_*_delete`, which asks both note tables
    // whether the session has another artifact.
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
        assert!(plan.contains(NOTES_COVERING_SEARCH), "{trigger}: {plan}");
        assert!(
            plan.contains(PROJECT_NOTES_COVERING_SEARCH),
            "{trigger}: {plan}"
        );
        assert!(!scans(&plan, "notes"), "{trigger}: {plan}");
        assert!(!scans(&plan, "project_notes"), "{trigger}: {plan}");
    }
}

#[test]
fn test_note_session_reads_and_delete_triggers_use_the_session_indexes() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    assert_note_session_reads_use_the_index(&conn);
}

/// The triggers' plans are only in the output when the connection is asked
/// for them, and asking leaves the connection as it was.
#[test]
fn test_trigger_plans_are_reported_only_when_asked_for() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    let delete = "DELETE FROM notes WHERE id = ?1";
    let without = query_plan(&conn, delete, params!["note"]);
    let with = query_plan_with_triggers(&conn, delete, params!["note"]);
    assert_eq!(
        without,
        "SEARCH notes USING INDEX sqlite_autoindex_notes_1 (id=?)"
    );
    assert!(
        trigger_plan(&with, "trg_cleanup_session_after_note_delete")
            .contains(NOTES_COVERING_SEARCH),
        "{with}"
    );
    assert!(
        !conn
            .db_config(DbConfig::SQLITE_DBCONFIG_TRIGGER_EQP)
            .unwrap(),
        "the connection is left reporting triggers"
    );
    assert_eq!(query_plan(&conn, delete, params!["note"]), without);
}

/// The lookups find the one row for their session among others, and a
/// session with neither kind of note finds nothing.
#[test]
fn test_note_and_project_note_are_found_by_their_session() {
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

    let mut notes = Vec::new();
    let mut project_notes = Vec::new();
    for i in 0..5 {
        let note_session = session("note");
        let note =
            Note::new(&branch.id, &format!("note {i}"), "body").with_session(&note_session.id);
        store.create_note(&note).unwrap();
        notes.push((note_session, note));

        let project_note_session = session("project note");
        let project_note = ProjectNote::new(&project.id, &format!("project note {i}"), "body")
            .with_session(&project_note_session.id);
        store.create_project_note(&project_note).unwrap();
        project_notes.push((project_note_session, project_note));
    }
    // Notes no session wrote sit in the index under NULL and match nothing.
    store
        .create_note(&Note::new_standalone(&branch.id, "written", "body"))
        .unwrap();
    store
        .create_project_note(&ProjectNote::new(&project.id, "written", "body"))
        .unwrap();

    for (note_session, note) in &notes {
        let found = store.get_note_by_session(&note_session.id).unwrap();
        assert_eq!(found.map(|found| found.id), Some(note.id.clone()));
        assert!(store
            .get_project_note_by_session(&note_session.id)
            .unwrap()
            .is_none());
    }
    for (project_note_session, project_note) in &project_notes {
        let found = store
            .get_project_note_by_session(&project_note_session.id)
            .unwrap();
        assert_eq!(found.map(|found| found.id), Some(project_note.id.clone()));
        assert!(store
            .get_note_by_session(&project_note_session.id)
            .unwrap()
            .is_none());
    }
    let neither = session("neither");
    assert!(store.get_note_by_session(&neither.id).unwrap().is_none());
    assert!(store
        .get_project_note_by_session(&neither.id)
        .unwrap()
        .is_none());
}

/// The cleanup trigger reads the indexes as part of a delete, so they have
/// to be current within the statement: a session goes with its last note,
/// and stays while it still has a project note.
#[test]
fn test_deleting_a_note_removes_its_session_only_when_no_note_is_left() {
    let store = Store::in_memory().unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let finished_session = || {
        let session = Session::new_running("write a note", Path::new("/tmp"));
        store.create_session(&session).unwrap();
        store
            .update_session_status(&session.id, SessionStatus::Completed, None, None)
            .unwrap();
        session
    };

    let only_note = finished_session();
    let note = Note::new(&branch.id, "only", "body").with_session(&only_note.id);
    store.create_note(&note).unwrap();
    store.delete_note(&note.id).unwrap();
    assert!(store.get_session(&only_note.id).unwrap().is_none());

    let both = finished_session();
    let note = Note::new(&branch.id, "one of two", "body").with_session(&both.id);
    store.create_note(&note).unwrap();
    let project_note = ProjectNote::new(&project.id, "two of two", "body").with_session(&both.id);
    store.create_project_note(&project_note).unwrap();
    store.delete_note(&note.id).unwrap();
    assert!(store.get_session(&both.id).unwrap().is_some());
    store.delete_project_note(&project_note.id).unwrap();
    assert!(store.get_session(&both.id).unwrap().is_none());
}
