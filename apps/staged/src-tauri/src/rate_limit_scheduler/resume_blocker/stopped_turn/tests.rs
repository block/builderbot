use serde_json::json;

use super::super::tests::{
    blocker, running_session, running_session_of, tool_call, tool_call_update, user_message,
};
use super::super::PENDING_TOOL_CALL_REASON;
use super::stopped_turn;
use crate::agent::MessageWriter;
use crate::store::{MessageRole, Session, Store};

/// A connection starts: the `initialize` row the driver has the writer
/// store once the agent has answered it.
async fn connection_starts(writer: &MessageWriter) {
    <MessageWriter as acp_client::MessageWriter>::on_initialize(
        writer,
        &acp_client::AcpInitializeMetadata {
            protocol_version: "1".to_string(),
            ..Default::default()
        },
    )
    .await;
}

/// A turn ends: the hidden row the driver records when `session/prompt` is
/// answered, `prompt_response` for a result and `prompt_error` for an error.
async fn turn_ends(writer: &MessageWriter, kind: &str) {
    <MessageWriter as acp_client::MessageWriter>::record_acp_event_metadata(
        writer,
        acp_client::AcpEventMetadata {
            event_kind: Some(kind.to_string()),
            content: Some(json!({ "stopReason": "end_turn" })),
            ..Default::default()
        },
    )
    .await;
}

/// A message the connection delivered itself, stored the way the driver
/// stores one: steered into the turn in flight, or served as the next
/// prompt by a connection that was holding. Either is a plain user row.
async fn connection_delivers(writer: &MessageWriter, text: &str) {
    writer.record_user_message(text, &[], &[]).await;
}

/// A shell call the agent started and has not finished.
async fn running_call(writer: &MessageWriter, id: &str, command: &str) {
    tool_call(writer, id, "Terminal", "pending", None).await;
    let input = json!({ "command": command });
    tool_call_update(writer, id, None, Some("in_progress"), Some(input), None).await;
}

async fn says(writer: &MessageWriter, text: &str) {
    writer.append_text(text).await;
    writer.finalize().await;
}

/// The visible rows of the stopped turn, by content.
fn stopped_turn_rows(store: &Store, session: &Session) -> Vec<(MessageRole, String)> {
    let messages = store.get_session_messages(&session.id).unwrap();
    let boundaries = store
        .get_session_turn_boundary_messages(&session.id)
        .unwrap();
    stopped_turn(&messages, &boundaries)
        .iter()
        .map(|message| (message.role.clone(), message.content.clone()))
        .collect()
}

/// How a steered message is stored: a plain user row, with nothing on it
/// that a run's prompt does not have. The rows around it are all there is
/// to tell it by.
#[tokio::test]
async fn a_steered_message_is_stored_as_a_plain_user_row() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "build the app");
    connection_starts(&writer).await;
    connection_delivers(&writer, "skip the tests").await;

    let rows = store.get_session_messages(&session.id).unwrap();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row.role, MessageRole::User);
        assert_eq!(row.acp, Default::default());
    }
}

/// The reported gap: a call was running, a message was steered into the
/// turn, and the turn then stopped. The steered message is the newest user
/// row, and the call in flight is before it.
#[tokio::test]
async fn a_call_in_flight_before_a_steered_message_still_blocks() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "build the app");
    connection_starts(&writer).await;
    running_call(&writer, "toolu_build", "./build.sh --release").await;
    connection_delivers(&writer, "skip the tests").await;
    says(&writer, "Noted, skipping the tests.").await;
    turn_ends(&writer, "prompt_error").await;

    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));

    // The result settles the call, as it would have with no steer.
    writer.record_tool_result("toolu_build", "built").await;
    assert_eq!(blocker(&store, &session), None);
}

/// A steered message with nothing after it is not a run's prompt either:
/// no connection started after it.
#[tokio::test]
async fn a_steered_message_that_nothing_followed_does_not_start_a_turn() {
    for ended_with in [None, Some("prompt_error")] {
        let (store, session, writer) = running_session();
        user_message(&store, &session, "build the app");
        connection_starts(&writer).await;
        running_call(&writer, "toolu_build", "./build.sh --release").await;
        connection_delivers(&writer, "skip the tests").await;
        if let Some(kind) = ended_with {
            turn_ends(&writer, kind).await;
        }

        assert_eq!(
            blocker(&store, &session),
            Some(PENDING_TOOL_CALL_REASON),
            "{ended_with:?}"
        );
    }
}

/// Several messages steered into one turn leave its start where it was.
#[tokio::test]
async fn every_steered_message_of_a_turn_leaves_its_start_alone() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "build the app");
    connection_starts(&writer).await;
    running_call(&writer, "toolu_build", "./build.sh --release").await;
    connection_delivers(&writer, "skip the tests").await;
    says(&writer, "Noted.").await;
    connection_delivers(&writer, "and the lints").await;
    says(&writer, "Noted.").await;

    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));
}

/// A turn that died with its process left a call that will never be
/// answered and no row to mark its end. The next run's prompt is followed
/// by that run's `initialize`, so it starts a turn and the dead call is not
/// held against the session.
#[tokio::test]
async fn a_call_left_by_a_dead_turn_is_not_held_against_a_later_run() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "build the app");
    connection_starts(&writer).await;
    running_call(&writer, "toolu_dead", "./build.sh --release").await;

    // The app quit. The session is continued later, on a new connection.
    user_message(&store, &session, "carry on");
    connection_starts(&writer).await;
    says(&writer, "Picking up where I left off.").await;
    turn_ends(&writer, "prompt_error").await;

    assert_eq!(blocker(&store, &session), None);
    assert_eq!(
        stopped_turn_rows(&store, &session),
        vec![(
            MessageRole::Assistant,
            "Picking up where I left off.".to_string()
        )]
    );

    // A message steered into the new turn does not reach back past its
    // start either.
    connection_delivers(&writer, "and run the tests").await;
    says(&writer, "Will do.").await;
    assert_eq!(blocker(&store, &session), None);
}

/// For a provider whose announcements block, a cut-off announcement in an
/// earlier turn must not block a later pause, steered message or not.
#[tokio::test]
async fn an_old_announcement_from_an_earlier_turn_does_not_block_a_later_pause() {
    let (store, session, writer) = running_session_of(Some("codex"));
    user_message(&store, &session, "audit the pages");
    connection_starts(&writer).await;
    tool_call(&writer, "call_cut", "Terminal", "pending", None).await;
    turn_ends(&writer, "prompt_error").await;
    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));

    // Resumed by hand. The new turn runs, takes a steered message, and
    // stops with nothing in flight.
    user_message(&store, &session, "Continue where you left off.");
    connection_starts(&writer).await;
    says(&writer, "Continuing.").await;
    connection_delivers(&writer, "skip the last page").await;
    says(&writer, "Skipping it.").await;
    turn_ends(&writer, "prompt_error").await;

    assert_eq!(blocker(&store, &session), None);
}

/// A connection that was holding or idle serves a follow-up as a new
/// prompt, and one that was interrupted sends the next message after the
/// cancelled turn is answered. Both follow a turn's end row, so they start
/// a turn although no `initialize` follows them.
#[tokio::test]
async fn a_message_after_a_turn_end_starts_a_turn_on_the_same_connection() {
    for end in ["prompt_response", "prompt_error"] {
        let (store, session, writer) = running_session();
        user_message(&store, &session, "build the app");
        connection_starts(&writer).await;
        running_call(&writer, "toolu_interrupted", "./build.sh --release").await;
        turn_ends(&writer, end).await;
        connection_delivers(&writer, "build the docs instead").await;
        says(&writer, "Building the docs.").await;

        assert_eq!(blocker(&store, &session), None, "{end}");

        // The new turn is in flight in its turn: a call it runs blocks,
        // and still does after a message is steered in.
        running_call(&writer, "toolu_docs", "./build-docs.sh").await;
        connection_delivers(&writer, "in dark mode").await;
        says(&writer, "Dark mode it is.").await;
        assert_eq!(
            blocker(&store, &session),
            Some(PENDING_TOOL_CALL_REASON),
            "{end}"
        );
    }
}

/// A turn whose end left no row (a `prompt_response` is stored only with
/// usage) cannot be told from one still in flight. The message a holding
/// connection serves next is then read as steered, and the earlier turn's
/// rows stay in. That errs toward a manual resume, never toward resuming
/// over a running call.
#[tokio::test]
async fn a_turn_end_that_left_no_row_keeps_the_earlier_start() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "build the app");
    connection_starts(&writer).await;
    running_call(&writer, "toolu_unsettled", "./build.sh --release").await;
    connection_delivers(&writer, "build the docs instead").await;
    says(&writer, "Building the docs.").await;

    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));
}

/// A connection that reattaches to a turn in flight writes an `initialize`
/// after that turn's output. It is not a new run: a message steered in
/// before it stays steered.
#[tokio::test]
async fn a_reattached_connection_does_not_restart_the_turn() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "build the app");
    connection_starts(&writer).await;
    running_call(&writer, "toolu_build", "./build.sh --release").await;
    connection_delivers(&writer, "skip the tests").await;
    says(&writer, "Noted.").await;
    connection_starts(&writer).await;
    says(&writer, "Still building.").await;

    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));
}

/// A transcript stored before connections wrote `initialize` rows has
/// nothing to show a steered message by. Every user message in it starts a
/// turn, as it always did, so a dead turn's call is not held against it.
#[tokio::test]
async fn a_transcript_with_no_connection_rows_starts_a_turn_at_every_user_message() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "build the app");
    running_call(&writer, "toolu_dead", "./build.sh --release").await;
    user_message(&store, &session, "carry on");
    says(&writer, "Picking up where I left off.").await;

    assert_eq!(blocker(&store, &session), None);

    // The first connection row changes that for what follows it only.
    user_message(&store, &session, "now the docs");
    connection_starts(&writer).await;
    running_call(&writer, "toolu_docs", "./build-docs.sh").await;
    connection_delivers(&writer, "in dark mode").await;
    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));
    assert_eq!(
        stopped_turn_rows(&store, &session)
            .iter()
            .filter(|(role, _)| *role == MessageRole::User)
            .count(),
        1,
        "the steered message is inside the turn"
    );
}
