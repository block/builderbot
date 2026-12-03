//! Query plans for the three statements behind the project search index
//! (`project_search.rs`): each is answered from its covering index
//! (`idx_notes_search`, `idx_project_notes_search`, `idx_reviews_search`,
//! migration 0058) and none opens `notes`, `project_notes` or `reviews`.
//! Opening `notes` or `project_notes` costs a walk of every note body's
//! overflow chain, which is what the indexes are there to avoid.
//!
//! As in `session_status_sql_tests.rs`, the plans are read from a store with
//! no statistics table, which is the planner a real store has.

use rusqlite::{params, Connection};

use super::models::*;
use super::project_search::{ProjectSearchItem, ITEM_QUERIES, MAX_TITLE_CHARS};
use super::session_status_sql_tests::query_plan;
use super::Store;

/// The table each of [`ITEM_QUERIES`] reads its items from, as the statement
/// names it, and the index that has to answer for it. In the statements'
/// order.
const SEARCH_INDEXES: [(&str, &str); 3] = [
    ("n", "idx_notes_search"),
    ("project_notes", "idx_project_notes_search"),
    ("r", "idx_reviews_search"),
];

/// Whether `plan` reads `table` (or its alias) exactly once, and that once
/// from `index` alone. `USING COVERING INDEX` is SQLite saying the index
/// holds every column the statement wants, so the table is not opened;
/// `USING INDEX` finds rows through the index and then opens the table for
/// each.
fn answers_from_index_alone(plan: &str, table: &str, index: &str) -> bool {
    let covering = format!("USING COVERING INDEX {index}");
    let mut reads = plan.lines().filter(|line| {
        ["SCAN", "SEARCH"].iter().any(|read| {
            line.strip_prefix(&format!("{read} {table}"))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        })
    });
    let first = reads.next();
    first.is_some_and(|line| line.contains(&covering)) && reads.next().is_none()
}

/// Every project search statement must be answered from its covering index.
pub(super) fn assert_project_search_reads_use_the_covering_indexes(conn: &Connection) {
    for ((sql, kind), (table, index)) in ITEM_QUERIES.into_iter().zip(SEARCH_INDEXES) {
        let plan = query_plan(conn, sql, params![MAX_TITLE_CHARS]);
        assert!(
            answers_from_index_alone(&plan, table, index),
            "{kind:?} search items: {plan}"
        );
    }
}

#[test]
fn test_project_search_reads_use_the_covering_indexes() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    assert_project_search_reads_use_the_covering_indexes(&conn);
}

/// The check above can fail. A statement that asks for one column its index
/// lacks, or that words the title filter in a way SQLite can't match to the
/// index's, goes back to reading the table, and the check says so.
#[test]
fn test_a_statement_outside_its_index_is_seen_to_read_the_table() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    let plan = |sql: &str| query_plan(&conn, sql, params![MAX_TITLE_CHARS]);
    let (notes_sql, _) = ITEM_QUERIES[0];
    let (table, index) = SEARCH_INDEXES[0];
    assert!(answers_from_index_alone(&plan(notes_sql), table, index));

    let extra_column = notes_sql.replacen("n.updated_at", "n.updated_at, n.created_at", 1);
    assert_ne!(extra_column, notes_sql);
    let extra_column = plan(&extra_column);
    assert!(
        !answers_from_index_alone(&extra_column, table, index),
        "{extra_column}"
    );

    let reworded = notes_sql.replacen("n.title <> ''", "length(n.title) > 0", 1);
    assert_ne!(reworded, notes_sql);
    let reworded = plan(&reworded);
    assert!(
        !answers_from_index_alone(&reworded, table, index),
        "{reworded}"
    );
}

/// How many entries `index` holds. Each index is partial on a non-empty
/// title, and SQLite only reads a partial index for a statement that says
/// the same.
fn entries(store: &Store, table: &str, index: &str) -> i64 {
    let conn = store.conn.lock().unwrap();
    conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM {table} INDEXED BY {index}
             WHERE title IS NOT NULL AND title <> ''"
        ),
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn search_item(store: &Store, id: &str) -> Option<ProjectSearchItem> {
    store
        .list_project_search_items()
        .unwrap()
        .into_iter()
        .find(|item| item.id == id)
}

/// The search read no longer looks at the tables, so what it returns is
/// whatever the indexes hold. A row is in its index only while it has a
/// title: it enters when it is first titled, carries each later title and
/// `updated_at`, and leaves when it is deleted.
#[test]
fn test_search_items_follow_a_row_as_it_is_titled_retitled_and_deleted() {
    let store = Store::in_memory().unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();

    // A project note starts as an untitled session stub, and a review
    // untitled: neither has an entry.
    let project_note = ProjectNote::new(&project.id, "", "");
    store.create_project_note(&project_note).unwrap();
    let review = Review::new(&branch.id, "abc123", ReviewScope::Commit);
    store.create_review(&review).unwrap();
    let note = Note::new(&branch.id, "Research the login flow", "");
    store.create_note(&note).unwrap();
    assert_eq!(
        entries(&store, "project_notes", "idx_project_notes_search"),
        0
    );
    assert_eq!(entries(&store, "reviews", "idx_reviews_search"), 0);
    assert_eq!(entries(&store, "notes", "idx_notes_search"), 1);
    assert!(search_item(&store, &project_note.id).is_none());
    assert!(search_item(&store, &review.id).is_none());

    // Titling each one puts it in its index, under the stored `updated_at`.
    store
        .update_project_note_title_and_content(&project_note.id, "Login plan", "body", None, None)
        .unwrap();
    store
        .update_review_title(&review.id, "Review login flow")
        .unwrap();
    assert_eq!(
        entries(&store, "project_notes", "idx_project_notes_search"),
        1
    );
    assert_eq!(entries(&store, "reviews", "idx_reviews_search"), 1);
    let found = search_item(&store, &project_note.id).unwrap();
    assert_eq!(found.title, "Login plan");
    let stored = store.get_project_note(&project_note.id).unwrap().unwrap();
    assert_eq!(found.updated_at, stored.updated_at);
    assert_eq!(
        search_item(&store, &review.id).unwrap().title,
        "Review login flow"
    );

    // A retitle replaces the entry rather than adding one, and a body the
    // size of a real note's changes nothing about what search returns.
    let body = "a long note body ".repeat(4_000);
    store
        .update_note_title_and_content(&note.id, "Login flow findings", &body, None, None)
        .unwrap();
    assert_eq!(entries(&store, "notes", "idx_notes_search"), 1);
    let found = search_item(&store, &note.id).unwrap();
    assert_eq!(found.title, "Login flow findings");
    let stored = store.get_note(&note.id).unwrap().unwrap();
    assert_eq!(found.updated_at, stored.updated_at);

    // A row whose title is emptied leaves its index, and search with it.
    {
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "UPDATE project_notes SET title = '' WHERE id = ?1",
            params![project_note.id],
        )
        .unwrap();
    }
    assert_eq!(
        entries(&store, "project_notes", "idx_project_notes_search"),
        0
    );
    assert!(search_item(&store, &project_note.id).is_none());

    // Deleting a row takes its entry with it.
    store.delete_note(&note.id).unwrap();
    store.delete_review(&review.id).unwrap();
    assert_eq!(entries(&store, "notes", "idx_notes_search"), 0);
    assert_eq!(entries(&store, "reviews", "idx_reviews_search"), 0);
    assert!(store.list_project_search_items().unwrap().is_empty());
}
