//! Query plans for the status-keyed `sessions` reads in
//! `session_status_sql.rs`.
//!
//! The plans are read from a fresh store with no rows. That is the planner a
//! real store has: Staged never runs `ANALYZE`, so there is no statistics
//! table and SQLite chooses by the shape of the statement and the indexes
//! alone.

use rusqlite::{params, Connection, ToSql};

use super::models::{CompletionReason, IndependentPhase};
use super::session_status_sql as sql;
use super::Store;

pub(super) fn query_plan(conn: &Connection, sql: &str, params: &[&dyn ToSql]) -> String {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let plan: Vec<String> = stmt
        .query_map(params, |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    plan.join("\n")
}

/// Each background poll, and the `get_active_sessions` snapshot, must find
/// its rows through `idx_sessions_status` and never by reading `sessions`
/// from end to end: a full read follows every session's prompt overflow chain
/// to reach `status`.
pub(super) fn assert_status_reads_use_the_index(conn: &Connection) {
    let status_only = "USING INDEX idx_sessions_status (status=?)";
    let status_and_reason = "USING INDEX idx_sessions_status (status=? AND completion_reason=?)";
    let detached = CompletionReason::Detached.as_str();
    let hold_stopped = CompletionReason::HoldStopped.as_str();
    let cases: [(&str, String, &[&dyn ToSql], &str, &str); 6] = [
        (
            "get_running_sessions",
            sql::running_sessions_sql(),
            params![],
            "sessions",
            status_only,
        ),
        (
            "get_detached_sessions",
            sql::detached_sessions_sql(),
            params![detached],
            "sessions",
            status_and_reason,
        ),
        (
            "get_hold_stopped_sessions_awaiting_note",
            sql::hold_stopped_sessions_awaiting_note_sql(),
            params![hold_stopped, " (storing)"],
            "s",
            status_and_reason,
        ),
        (
            "get_disconnected_sessions",
            sql::disconnected_sessions_sql(),
            params![],
            "sessions",
            status_only,
        ),
        (
            "get_active_sessions",
            sql::active_sessions_sql(),
            params![],
            "sessions",
            status_only,
        ),
        (
            "get_rate_limited_paused_sessions",
            sql::rate_limited_paused_sessions_sql(),
            params![],
            "sessions",
            status_and_reason,
        ),
    ];
    for (name, sql, params, table, search) in cases {
        let plan = query_plan(conn, &sql, params);
        assert!(
            plan.contains(&format!("SEARCH {table} {search}")),
            "{name}: {plan}"
        );
        assert!(
            !plan
                .lines()
                .any(|line| line.ends_with(&format!("SCAN {table}"))),
            "{name}: {plan}"
        );
    }
}

#[test]
fn test_status_polls_query_plans_use_the_status_index() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    assert_status_reads_use_the_index(&conn);
}

/// The clustering check of a turn that failed with `auth_required` finds the
/// running rows through the status index and each one's branch by its key.
#[test]
fn test_other_running_local_sessions_query_plan_uses_the_status_index() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    let plan = query_plan(
        &conn,
        sql::other_running_local_session_ids_of_provider_sql(),
        params!["claude", "session"],
    );
    assert!(
        plan.contains("SEARCH s USING INDEX idx_sessions_status (status=?)"),
        "{plan}"
    );
    assert!(
        !plan
            .lines()
            .any(|line| line.ends_with("SCAN s") || line.ends_with("SCAN b")),
        "{plan}"
    );
}

/// The launch pass that looks for integrations a quit cut short reads the
/// rows by status too, one search of the index for each half of its `OR`,
/// and never the table from end to end.
#[test]
fn test_interrupted_integrations_query_plan_uses_the_status_index() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    let plan = query_plan(
        &conn,
        &sql::independent_sessions_interrupted_integrating_sql(),
        params![
            IndependentPhase::Integrating.as_str(),
            CompletionReason::AppQuit.as_str()
        ],
    );
    assert!(
        plan.contains("SEARCH sessions USING INDEX idx_sessions_status (status=?)"),
        "{plan}"
    );
    assert!(
        plan.contains(
            "SEARCH sessions USING INDEX idx_sessions_status (status=? AND completion_reason=?)"
        ),
        "{plan}"
    );
    assert!(
        !plan.lines().any(|line| line.ends_with("SCAN sessions")),
        "{plan}"
    );
}

/// `completed` is nearly every row, so the branch's completed sessions must
/// be found through the branch index. Left to itself SQLite takes
/// `idx_sessions_status` here; the `+` on the statement's `status` term is
/// what stops it, and it names no index that could go missing.
#[test]
fn test_completed_sessions_for_branch_query_plan_stays_on_the_branch_index() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    let plan = query_plan(
        &conn,
        &sql::completed_sessions_for_branch_since_sql(),
        params!["branch", 0_i64],
    );
    assert!(
        plan.contains("SEARCH sessions USING INDEX idx_sessions_branch (branch_id=?)"),
        "{plan}"
    );
    assert!(!plan.contains("idx_sessions_status"), "{plan}");
    assert!(
        !sql::completed_sessions_for_branch_since_sql().contains("INDEXED BY"),
        "a named index makes the read fail outright if the index goes"
    );
}
