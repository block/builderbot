//! [`Store::credential_signs`]: what counts as the provider's answer, which
//! refusal is reported, what is read of the messages around it, and how the
//! three statements find their rows.

use std::path::Path;

use rusqlite::params;
use serde_json::json;

use super::credential_signs::{newest_answer_sql, MESSAGES_SINCE_SQL, NEWEST_REFUSAL_SQL};
use super::models::{AcpMessageMetadata, MessageRole, Session};
use super::session_status_sql_tests::query_plan;
use super::{CredentialSigns, SinceRefusal, Store};

/// ACP `auth_required`.
const REFUSED: i64 = -32000;
const PROMPT: &str = "carry on where you left off";

fn session(store: &Store) -> String {
    let session = Session::new_running("work", Path::new("/tmp"));
    store.create_session(&session).expect("session");
    session.id
}

fn message(store: &Store, session_id: &str, role: MessageRole, content: &str) -> i64 {
    store
        .add_session_message(session_id, role, content)
        .expect("message")
}

/// A hidden ACP row of `kind`, as the writer stores one.
fn event(store: &Store, session_id: &str, kind: &str, content: serde_json::Value) -> i64 {
    store
        .add_acp_metadata_message(
            session_id,
            &AcpMessageMetadata {
                acp_event_kind: Some(kind.to_string()),
                acp_content: Some(content),
                ..Default::default()
            },
        )
        .expect("acp row")
}

fn refusal(store: &Store, session_id: &str) -> i64 {
    event(
        store,
        session_id,
        "prompt_error",
        json!({ "code": REFUSED, "message": "Authentication required" }),
    )
}

fn signs(store: &Store, session_id: &str) -> CredentialSigns {
    store
        .credential_signs(&[session_id.to_string()], REFUSED, PROMPT)
        .expect("read")[0]
}

fn answered_id(store: &Store, session_id: &str) -> Option<i64> {
    signs(store, session_id).answered.map(|row| row.id)
}

#[test]
fn a_session_with_nothing_recorded_shows_nothing() {
    let store = Store::in_memory().unwrap();
    let id = session(&store);
    message(&store, &id, MessageRole::User, "do the thing");

    assert_eq!(signs(&store, &id), CredentialSigns::default());
}

/// A tool call, a result the agent did not mark as an error and the prompt
/// response of a turn that ran to an end of the provider's making are the
/// provider's answers. A tool result, agent text, an error result and a
/// row tagged with an origin are not.
#[test]
fn the_newest_row_the_provider_answered_for_is_the_answer() {
    let store = Store::in_memory().unwrap();
    let id = session(&store);

    let call = message(&store, &id, MessageRole::ToolCall, "Run the tests");
    message(&store, &id, MessageRole::ToolResult, "ok");
    message(&store, &id, MessageRole::Assistant, "Please run /login");
    event(
        &store,
        &id,
        "response_result",
        json!({ "type": "result", "is_error": true }),
    );
    store
        .add_acp_metadata_message(
            &id,
            &AcpMessageMetadata {
                acp_event_kind: Some("prompt_response".to_string()),
                acp_content: Some(json!({ "stopReason": "end_turn" })),
                acp_origin: Some("replay".to_string()),
                ..Default::default()
            },
        )
        .expect("replayed row");
    assert_eq!(answered_id(&store, &id), Some(call));

    let result = event(
        &store,
        &id,
        "response_result",
        json!({ "type": "result", "is_error": false }),
    );
    assert_eq!(answered_id(&store, &id), Some(result));

    for stop_reason in ["end_turn", "max_tokens", "max_turn_requests", "refusal"] {
        let response = event(
            &store,
            &id,
            "prompt_response",
            json!({ "stopReason": stop_reason }),
        );
        assert_eq!(answered_id(&store, &id), Some(response), "{stop_reason}");
    }
    let answer = signs(&store, &id).answered.expect("answered");
    assert!(answer.created_at > 0);
}

/// The driver records a prompt response for any stop reason. The one a
/// session gives when it is stopped, or when its turn is cancelled to make
/// way for a steered message, is the agent's answer to the cancel, not its
/// provider's to a request. Nor is a response whose stop reason cannot be
/// read. The read that asks whether a turn reached the provider at all
/// keeps counting both.
#[test]
fn the_prompt_response_of_a_cancelled_turn_is_not_an_answer() {
    let store = Store::in_memory().unwrap();
    let id = session(&store);
    let since = super::now_timestamp();

    event(
        &store,
        &id,
        "prompt_response",
        json!({ "stopReason": "cancelled", "usage": { "totalTokens": 12 } }),
    );
    event(&store, &id, "prompt_response", json!({ "usage": {} }));
    assert_eq!(answered_id(&store, &id), None);
    assert!(store.session_reached_provider_since(&id, since).unwrap());

    // An answer before the cancelled response is still the newest answer.
    let other = session(&store);
    let call = message(&store, &other, MessageRole::ToolCall, "Run the tests");
    event(
        &store,
        &other,
        "prompt_response",
        json!({ "stopReason": "cancelled" }),
    );
    assert_eq!(answered_id(&store, &other), Some(call));
}

/// A refusal is reported when it is newer than the session's last answer:
/// a session answered and then refused was refused, and one refused and
/// then answered was answered.
#[test]
fn a_refusal_is_reported_only_after_the_last_answer() {
    let store = Store::in_memory().unwrap();
    let id = session(&store);

    message(&store, &id, MessageRole::ToolCall, "Run the tests");
    let first = refusal(&store, &id);
    let refused = signs(&store, &id).refused.expect("refused");
    assert_eq!(refused.at.id, first);
    assert!(!refused.of_prompt);
    assert_eq!(refused.since, SinceRefusal::Nothing);

    // Answered again: the refusal is behind it.
    let call = message(&store, &id, MessageRole::ToolCall, "Run them again");
    assert_eq!(
        signs(&store, &id),
        CredentialSigns {
            answered: signs(&store, &id).answered,
            refused: None,
        }
    );
    assert_eq!(answered_id(&store, &id), Some(call));

    // Refused twice since: the newer one.
    refusal(&store, &id);
    let second = refusal(&store, &id);
    assert_eq!(signs(&store, &id).refused.expect("refused").at.id, second);
}

/// Only the code asked about is a refusal: another prompt error is some
/// other failure, and a row whose content is not an error object is none.
#[test]
fn a_prompt_error_with_another_code_is_not_a_refusal() {
    let store = Store::in_memory().unwrap();
    let id = session(&store);

    event(
        &store,
        &id,
        "prompt_error",
        json!({ "code": -32603, "message": "Internal error" }),
    );
    event(
        &store,
        &id,
        "prompt_error",
        json!("Authentication required"),
    );
    store
        .add_acp_metadata_message(
            &id,
            &AcpMessageMetadata {
                acp_event_kind: Some("prompt_error".to_string()),
                ..Default::default()
            },
        )
        .expect("row with no content");
    assert_eq!(signs(&store, &id).refused, None);

    assert!(store
        .credential_signs(std::slice::from_ref(&id), -32603, PROMPT)
        .unwrap()[0]
        .refused
        .is_some());
}

/// What was sent to the agent around the refusal: the prompt asked about
/// between the last answer and the refusal makes the refusal that prompt's;
/// after the refusal it is a resume under way; any other message after it
/// is a turn of the user's own.
#[test]
fn the_messages_around_a_refusal_say_whose_it_is_and_what_followed() {
    let store = Store::in_memory().unwrap();

    // Refused, then sent the prompt, then refused again: the second
    // refusal is the prompt's.
    let id = session(&store);
    message(&store, &id, MessageRole::ToolCall, "Run the tests");
    refusal(&store, &id);
    let sent_at = super::now_timestamp();
    let sent = message(&store, &id, MessageRole::User, PROMPT);
    let resuming = signs(&store, &id).refused.expect("refused");
    assert!(!resuming.of_prompt);
    // With the row that holds the prompt, and when it was stored.
    let SinceRefusal::PromptSent(mark) = resuming.since else {
        panic!("the prompt was sent: {:?}", resuming.since);
    };
    assert_eq!(mark.id, sent);
    assert!(mark.created_at >= sent_at, "{mark:?}");
    // What the agent replays of the session as it loads it changes nothing.
    store
        .add_acp_metadata_message_with_role(
            &id,
            MessageRole::User,
            &AcpMessageMetadata {
                acp_event_kind: Some("user_message_chunk".to_string()),
                ..Default::default()
            },
        )
        .expect("replayed message");
    assert_eq!(
        signs(&store, &id).refused.expect("refused").since,
        SinceRefusal::PromptSent(mark)
    );
    let again = refusal(&store, &id);
    let refused_again = signs(&store, &id).refused.expect("refused");
    assert_eq!(refused_again.at.id, again);
    assert!(refused_again.of_prompt);
    assert_eq!(refused_again.since, SinceRefusal::Nothing);

    // The prompt, then an answer, then a refusal: the agent that took the
    // prompt was answered first, and the refusal is not the prompt's.
    let id = session(&store);
    refusal(&store, &id);
    message(&store, &id, MessageRole::User, PROMPT);
    message(&store, &id, MessageRole::ToolCall, "Check the work");
    refusal(&store, &id);
    assert!(!signs(&store, &id).refused.expect("refused").of_prompt);

    // Another message after the refusal.
    let id = session(&store);
    refusal(&store, &id);
    message(&store, &id, MessageRole::User, "try again");
    let retried = signs(&store, &id).refused.expect("refused");
    assert!(!retried.of_prompt);
    assert_eq!(retried.since, SinceRefusal::OtherMessage);
    // The prompt and then another message, as when a session resumed in
    // an earlier run is messaged by its user: still the prompt, with the
    // row it was sent in, which is how a reader tells how long ago that
    // was.
    let id = session(&store);
    refusal(&store, &id);
    let sent = message(&store, &id, MessageRole::User, PROMPT);
    message(&store, &id, MessageRole::User, "try again");
    let SinceRefusal::PromptSent(mark) = signs(&store, &id).refused.expect("refused").since else {
        panic!("the prompt was sent");
    };
    assert_eq!(mark.id, sent);
    // The prompt in another session's transcript is not this one's.
    let other = session(&store);
    refusal(&store, &other);
    assert_eq!(
        signs(&store, &other).refused.expect("refused").since,
        SinceRefusal::Nothing
    );
}

#[test]
fn every_session_is_read_under_one_reader_in_the_order_given() {
    let store = Store::in_memory().unwrap();
    let ids: Vec<String> = (0..6).map(|_| session(&store)).collect();
    let call = message(&store, &ids[1], MessageRole::ToolCall, "Run the tests");
    let refused = refusal(&store, &ids[4]);
    let asked: Vec<String> = ids.iter().rev().cloned().collect();

    let watcher = store.watch_calls();
    let signs = store.credential_signs(&asked, REFUSED, PROMPT).unwrap();
    let calls = watcher.calls();

    assert_eq!(signs.len(), asked.len());
    assert_eq!(signs[4].answered.map(|row| row.id), Some(call));
    assert_eq!(signs[1].refused.map(|refusal| refusal.at.id), Some(refused));
    assert_eq!(
        signs
            .iter()
            .filter(|signs| **signs != CredentialSigns::default())
            .count(),
        2
    );
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(!calls[0].write, "{calls:?}");
    assert!(
        calls[0].at.contains("store/credential_signs.rs"),
        "{calls:?}"
    );

    assert!(store
        .credential_signs(&[], REFUSED, PROMPT)
        .unwrap()
        .is_empty());
    assert_eq!(watcher.calls(), vec![]);
}

/// Each statement reaches its session's rows through an index on
/// `session_id` and takes them in id order from it: no pass over
/// `session_messages`, and no sort. The answer is the first match from the
/// newest row back, so a session that has just been working is read a few
/// rows deep.
#[test]
fn the_three_statements_search_the_sessions_rows_by_index() {
    let store = Store::in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    let cases = [
        ("answer", newest_answer_sql(), params!["s"].to_vec()),
        (
            "refusal",
            NEWEST_REFUSAL_SQL.to_string(),
            params!["s", 0, REFUSED].to_vec(),
        ),
        (
            "messages",
            MESSAGES_SINCE_SQL.to_string(),
            params!["s", 0, PROMPT].to_vec(),
        ),
    ];

    for (name, sql, params) in cases {
        let plan = query_plan(&conn, &sql, &params);
        assert!(
            plan.contains("SEARCH session_messages USING INDEX") && plan.contains("(session_id=?"),
            "{name}: {plan}"
        );
        assert!(!plan.contains("SCAN"), "{name}: {plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{name}: {plan}");
    }
}
