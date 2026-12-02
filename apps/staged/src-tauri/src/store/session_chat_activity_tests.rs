//! `Store::session_chat_activity`: what it reads, and what it returns when a
//! session's timestamps and ids disagree.
//!
//! The timeline asks once per note row, so the read must reach the newest
//! reply without reading the session: not its `agent_message_chunk` rows,
//! which follow the reply they belong to, and not the rest of its hidden
//! rows.

use std::path::Path;

use rusqlite::params;

use super::messages::{session_chat_activity_sql, AUTHORED_EVENT_KINDS, VISIBLE_ASSISTANT_FILTER};
use super::models::*;
use super::session_status_sql_tests::query_plan;
use super::Store;

fn store_with_session() -> (Store, Session) {
    let store = Store::in_memory().unwrap();
    let session = Session::new_running("test", Path::new("/tmp"));
    store.create_session(&session).unwrap();
    (store, session)
}

fn set_created_at(store: &Store, id: i64, created_at: i64) {
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE session_messages SET created_at = ?1 WHERE id = ?2",
            params![created_at, id],
        )
        .unwrap();
}

fn reply(store: &Store, session: &Session, created_at: i64) -> i64 {
    let id = store
        .add_session_message(&session.id, MessageRole::Assistant, "reply")
        .unwrap();
    set_created_at(store, id, created_at);
    id
}

fn hidden(store: &Store, session: &Session, kind: &str, created_at: i64) -> i64 {
    let id = store
        .add_acp_metadata_message(
            &session.id,
            &AcpMessageMetadata {
                acp_event_kind: Some(kind.to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    set_created_at(store, id, created_at);
    id
}

fn last_reply_at(store: &Store, session: &Session) -> Option<i64> {
    store.session_chat_activity(&session.id).unwrap().0
}

/// What the read returned before it was rewritten: the latest `created_at`
/// of any reply the chat shows, found by testing every row of the session.
fn latest_reply_stamp(store: &Store, session: &Session) -> Option<i64> {
    store
        .conn
        .lock()
        .unwrap()
        .query_row(
            &format!(
                "SELECT MAX(created_at) FROM session_messages
                 WHERE session_id = ?1 AND {VISIBLE_ASSISTANT_FILTER}"
            ),
            params![session.id],
            |row| row.get(0),
        )
        .unwrap()
}

/// Each of the read's walks is a search of `idx_session_messages_acp_event`
/// on both its columns, which is what lets it step over the rows of every
/// other event kind, and comes back in id order with nothing to sort.
#[test]
fn test_chat_activity_query_plan_searches_by_event_kind() {
    let (store, _) = store_with_session();
    let conn = store.conn.lock().unwrap();
    let plan = query_plan(&conn, &session_chat_activity_sql(), params!["session"]);

    let search = "SEARCH session_messages USING INDEX idx_session_messages_acp_event \
                  (session_id=? AND acp_event_kind=?)";
    assert_eq!(
        plan.matches(search).count(),
        1 + AUTHORED_EVENT_KINDS.len(),
        "{plan}"
    );
    // And nothing else reads the table.
    assert_eq!(
        plan.lines()
            .filter(|line| line.contains(" session_messages "))
            .count(),
        1 + AUTHORED_EVENT_KINDS.len(),
        "{plan}"
    );
    assert!(!plan.contains("TEMP B-TREE"), "{plan}");
    assert!(
        plan.contains("SEARCH sessions USING INDEX sqlite_autoindex_sessions_1 (id=?)"),
        "{plan}"
    );
}

/// With rows written in time order, as they always are unless the clock is
/// set back, the read returns what `MAX(created_at)` did, whatever follows
/// the newest reply: its own chunks, tool rows, a user message, other hidden
/// rows, or one of Staged's own notices, which is a reply too.
#[test]
fn test_chat_activity_matches_the_latest_stamp_when_rows_are_in_time_order() {
    let (store, session) = store_with_session();
    let mut clock = 1_000;
    let mut tick = || {
        clock += 10;
        clock
    };
    let check = |what: &str, expected: Option<i64>| {
        assert_eq!(last_reply_at(&store, &session), expected, "{what}");
        assert_eq!(latest_reply_stamp(&store, &session), expected, "{what}");
    };
    check("an empty session", None);

    hidden(&store, &session, "initialize", tick());
    let user = store
        .add_session_message(&session.id, MessageRole::User, "prompt")
        .unwrap();
    set_created_at(&store, user, tick());
    check("no reply yet", None);

    let first = tick();
    reply(&store, &session, first);
    for _ in 0..50 {
        hidden(&store, &session, "agent_message_chunk", tick());
    }
    check("a reply behind its own chunks", Some(first));

    // Tool rows have no event kind when they are written, as a reply has
    // none, so the walk passes them on its way back to the reply.
    for role in [MessageRole::ToolCall, MessageRole::ToolResult] {
        let id = store
            .add_tool_session_message(&session.id, role, "tool", "call-1")
            .unwrap();
        set_created_at(&store, id, tick());
    }
    hidden(&store, &session, "usage_update", tick());
    check("tool rows after the reply", Some(first));

    let second = tick();
    reply(&store, &session, second);
    hidden(&store, &session, "agent_message_chunk", tick());
    hidden(&store, &session, "response_result", tick());
    check("a second reply", Some(second));

    let notice = store
        .add_authored_session_message(
            &session.id,
            MessageRole::Assistant,
            "Staged says so.",
            AUTHORED_EVENT_KINDS[0],
        )
        .unwrap();
    let notice_at = tick();
    set_created_at(&store, notice, notice_at);
    check("a notice Staged wrote", Some(notice_at));

    let third = tick();
    reply(&store, &session, third);
    check("a reply after the notice", Some(third));
}

/// Every kind of row Staged writes with content of its own is a reply the
/// chat shows, so each must be found, and found on its own.
#[test]
fn test_chat_activity_counts_a_notice_of_every_authored_kind() {
    for kind in AUTHORED_EVENT_KINDS {
        let (store, session) = store_with_session();
        let notice = store
            .add_authored_session_message(&session.id, MessageRole::Assistant, "Notice.", kind)
            .unwrap();
        set_created_at(&store, notice, 7_000);
        assert_eq!(last_reply_at(&store, &session), Some(7_000), "{kind}");
        assert_eq!(latest_reply_stamp(&store, &session), Some(7_000), "{kind}");
    }
}

/// The read looks for replies under no event kind and under the authored
/// kinds, so a visible row of any other kind would be one it misses. The
/// store will not write one.
#[test]
fn test_an_unlisted_event_kind_cannot_be_authored() {
    let (store, session) = store_with_session();
    let error = store
        .add_authored_session_message(
            &session.id,
            MessageRole::Assistant,
            "Notice.",
            "some_new_notice",
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("AUTHORED_EVENT_KINDS"),
        "{error}"
    );
    assert!(store.get_session_messages(&session.id).unwrap().is_empty());
    assert_eq!(last_reply_at(&store, &session), None);
}

/// The one case where the read and `MAX(created_at)` part ways: the clock was
/// set back between two replies, so the newer reply carries the earlier
/// stamp. The read is newest by id, and returns the newer reply's stamp.
///
/// What follows from it is pinned too. The value only ever reports less than
/// `MAX(created_at)` would, never a reply that is not there, and
/// `mark_session_chat_read`, which still compares against the latest stamp,
/// goes on to record the read, so a chat the button shows as unread can
/// always be cleared by opening it.
#[test]
fn test_chat_activity_follows_id_order_when_the_clock_was_set_back() {
    let (store, session) = store_with_session();
    let now = super::now_timestamp();
    // Written first, stamped an hour ahead of the reply after it.
    let before_the_clock_change = now - 1_000;
    let after_the_clock_change = before_the_clock_change - 3_600_000;
    reply(&store, &session, before_the_clock_change);
    hidden(
        &store,
        &session,
        "agent_message_chunk",
        before_the_clock_change,
    );
    reply(&store, &session, after_the_clock_change);
    hidden(
        &store,
        &session,
        "agent_message_chunk",
        after_the_clock_change,
    );

    assert_eq!(
        latest_reply_stamp(&store, &session),
        Some(before_the_clock_change)
    );
    assert_eq!(
        last_reply_at(&store, &session),
        Some(after_the_clock_change)
    );

    // Unread by either measure, and opening the chat clears it by both.
    assert_eq!(store.session_chat_activity(&session.id).unwrap().1, None);
    store.mark_session_chat_read(&session.id).unwrap();
    let read_at = store.session_chat_activity(&session.id).unwrap().1;
    assert!(read_at.is_some_and(|read_at| read_at >= before_the_clock_change));

    // A reply written after the read, once the clock has caught up, is
    // unread again.
    let later = read_at.unwrap() + 1;
    reply(&store, &session, later);
    assert_eq!(last_reply_at(&store, &session), Some(later));
    assert_eq!(latest_reply_stamp(&store, &session), Some(later));
}

/// Within one event kind the newest row by id wins, and between the kinds
/// the later stamp does: a notice and a reply are both replies, and whichever
/// was written last is the session's newest.
#[test]
fn test_chat_activity_takes_the_later_of_the_newest_reply_and_the_newest_notice() {
    let (store, session) = store_with_session();
    let notice = |created_at: i64| {
        let id = store
            .add_authored_session_message(
                &session.id,
                MessageRole::Assistant,
                "Notice.",
                AUTHORED_EVENT_KINDS[0],
            )
            .unwrap();
        set_created_at(&store, id, created_at);
    };

    reply(&store, &session, 1_000);
    notice(2_000);
    assert_eq!(last_reply_at(&store, &session), Some(2_000));
    reply(&store, &session, 3_000);
    notice(4_000);
    reply(&store, &session, 5_000);
    assert_eq!(last_reply_at(&store, &session), Some(5_000));
    assert_eq!(latest_reply_stamp(&store, &session), Some(5_000));
}
