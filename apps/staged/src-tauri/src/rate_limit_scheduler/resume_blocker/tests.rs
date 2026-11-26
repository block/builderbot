use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use super::super::{
    admit_for_resume, auto_recovery_from_metadata, is_due, metadata_for_state,
    pause_for_rate_limit, RateLimitAutoRecovery, RateLimitScheduler, MAX_AUTO_RETRY_ATTEMPTS,
    NETWORK_PAUSE_KIND,
};
use super::{auto_resume_blocker, PENDING_TOOL_CALL_REASON};
use crate::agent::MessageWriter;
use crate::store::{MessageRole, Session, Store};

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

/// A running session with an agent session to reload, and the writer its
/// agent's output goes through.
fn running_session() -> (Arc<Store>, Session, MessageWriter) {
    let store = Arc::new(Store::in_memory().unwrap());
    let session = Session::new_running("test", Path::new("/tmp")).with_agent("agent-session");
    store.create_session(&session).unwrap();
    let writer = MessageWriter::new(session.id.clone(), Arc::clone(&store));
    (store, session, writer)
}

fn user_message(store: &Store, session: &Session, text: &str) {
    store
        .add_session_message(&session.id, MessageRole::User, text)
        .unwrap();
}

fn blocker(store: &Store, session: &Session) -> Option<&'static str> {
    auto_resume_blocker(store, session).unwrap()
}

/// Record a `tool_call` the way the driver does: the row, then its ACP
/// metadata.
async fn tool_call(
    writer: &MessageWriter,
    id: &str,
    title: &str,
    status: &str,
    raw_input: Option<Value>,
) {
    writer.record_tool_call(id, title, raw_input.as_ref()).await;
    <MessageWriter as acp_client::MessageWriter>::record_tool_call_metadata(
        writer,
        acp_client::AcpToolCallMetadata {
            event_kind: Some("tool_call".to_string()),
            tool_call_id: Some(id.to_string()),
            tool_status: Some(status.to_string()),
            raw_input,
            ..Default::default()
        },
    )
    .await;
}

/// Record a `tool_call_update` the way the driver does: the title and
/// input, then its ACP metadata, then the result it carries.
async fn tool_call_update(
    writer: &MessageWriter,
    id: &str,
    title: Option<&str>,
    status: Option<&str>,
    raw_input: Option<Value>,
    result: Option<&str>,
) {
    if title.is_some() || raw_input.is_some() {
        writer
            .update_tool_call_title(id, title, raw_input.as_ref())
            .await;
    }
    <MessageWriter as acp_client::MessageWriter>::record_tool_call_metadata(
        writer,
        acp_client::AcpToolCallMetadata {
            event_kind: Some("tool_call_update".to_string()),
            tool_call_id: Some(id.to_string()),
            tool_status: status.map(str::to_string),
            raw_input,
            ..Default::default()
        },
    )
    .await;
    if let Some(result) = result {
        writer.record_tool_result(id, result).await;
    }
}

/// A shell call as the Claude bridge reports one from start to finish: the
/// announcement when the stream opens the tool-use block, the input once
/// the message is complete, then the result.
async fn finished_claude_call(writer: &MessageWriter, id: &str, command: &str) {
    tool_call(writer, id, "Terminal", "pending", None).await;
    let input = json!({ "command": command });
    tool_call_update(writer, id, Some(command), None, Some(input), None).await;
    tool_call_update(writer, id, None, Some("completed"), None, Some("ok")).await;
}

#[test]
fn detects_unmatched_tool_call_as_auto_resume_blocker() {
    let (store, session, _writer) = running_session();
    store
        .add_session_message(&session.id, MessageRole::ToolCall, "{}")
        .unwrap();

    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));

    store
        .add_session_message(&session.id, MessageRole::ToolResult, "{}")
        .unwrap();
    assert_eq!(blocker(&store, &session), None);
}

#[test]
fn detects_unmatched_parallel_tool_calls_as_auto_resume_blocker() {
    let (store, session, _writer) = running_session();

    // Two parallel calls, one result: call B still has no result even
    // though the most recent message is a ToolResult.
    store
        .add_session_message(&session.id, MessageRole::ToolCall, "A")
        .unwrap();
    store
        .add_session_message(&session.id, MessageRole::ToolCall, "B")
        .unwrap();
    store
        .add_session_message(&session.id, MessageRole::ToolResult, "A")
        .unwrap();
    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));

    store
        .add_session_message(&session.id, MessageRole::ToolResult, "B")
        .unwrap();
    assert_eq!(blocker(&store, &session), None);
}

#[test]
fn ignores_unmatched_tool_calls_from_earlier_turns() {
    let (store, session, _writer) = running_session();

    // A past turn died mid-tool-call (an app quit, a crash): its ToolCall
    // row never gets a ToolResult, permanently.
    user_message(&store, &session, "do the thing");
    store
        .add_session_message(&session.id, MessageRole::ToolCall, "A")
        .unwrap();

    // The turn that hit the limit starts at the next User message and
    // stopped outside any tool call, so the stale call above must not
    // downgrade this pause to manual resume.
    user_message(&store, &session, "continue");
    store
        .add_session_message(&session.id, MessageRole::Assistant, "working on it")
        .unwrap();
    assert_eq!(blocker(&store, &session), None);

    // An unmatched call inside the limited turn itself still blocks.
    store
        .add_session_message(&session.id, MessageRole::ToolCall, "B")
        .unwrap();
    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));
}

#[test]
fn a_session_with_no_agent_session_is_blocked() {
    let store = Store::in_memory().unwrap();
    let session = Session::new_running("test", Path::new("/tmp"));
    store.create_session(&session).unwrap();

    assert_eq!(blocker(&store, &session), Some("missing_agent_session_id"));
}

/// The stream was cut after it opened the tool-use block: the call was
/// announced, has no input and was never run.
#[tokio::test]
async fn a_bare_announcement_does_not_block() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "do the thing");
    tool_call(&writer, "toolu_cut", "Terminal", "pending", None).await;

    assert_eq!(blocker(&store, &session), None);
}

/// The stream was cut while the input was arriving. The bridge had refined
/// the announcement with a title by then, which makes the row a
/// `tool_call_update`, still with no input.
#[tokio::test]
async fn an_announcement_refined_before_its_input_arrived_does_not_block() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "write the note");
    tool_call(&writer, "toolu_cut", "Write", "pending", None).await;
    tool_call_update(
        &writer,
        "toolu_cut",
        Some("Write /tmp/note.md"),
        None,
        None,
        None,
    )
    .await;

    let rows = store.get_session_messages(&session.id).unwrap();
    assert_eq!(
        rows[1].acp.acp_event_kind.as_deref(),
        Some("tool_call_update")
    );
    assert_eq!(rows[1].acp.acp_tool_status.as_deref(), Some("pending"));
    assert_eq!(blocker(&store, &session), None);
}

/// A finished call does not always get a result row.
#[tokio::test]
async fn a_completed_call_with_no_result_row_does_not_block() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "look at the screenshot");
    tool_call(&writer, "toolu_read", "Read", "pending", None).await;
    let input = json!({ "file_path": "/tmp/shot.png" });
    tool_call_update(&writer, "toolu_read", None, None, Some(input), None).await;
    tool_call_update(&writer, "toolu_read", None, Some("completed"), None, None).await;

    assert_eq!(blocker(&store, &session), None);

    tool_call(&writer, "toolu_failed", "Read", "pending", None).await;
    tool_call_update(&writer, "toolu_failed", None, Some("failed"), None, None).await;
    assert_eq!(blocker(&store, &session), None);
}

/// The call has its input, so it may have been running.
#[tokio::test]
async fn a_pending_call_that_carries_input_blocks() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "run the migration");
    tool_call(&writer, "toolu_run", "Terminal", "pending", None).await;
    let input = json!({ "command": "./migrate.sh" });
    tool_call_update(&writer, "toolu_run", None, None, Some(input), None).await;

    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));

    // Its result settles it, whatever its status still says.
    writer.record_tool_result("toolu_run", "migrated").await;
    assert_eq!(blocker(&store, &session), None);
}

/// A tool that takes no input still gets one, an empty object, before it
/// runs.
#[tokio::test]
async fn a_pending_call_with_an_empty_input_blocks() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "list the sessions");
    tool_call(&writer, "toolu_list", "list_sessions", "pending", None).await;
    tool_call_update(&writer, "toolu_list", None, None, Some(json!({})), None).await;

    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));
}

#[tokio::test]
async fn an_in_progress_call_blocks() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "wait for the build");
    tool_call(&writer, "toolu_wait", "wait", "pending", None).await;
    let input = json!({ "seconds": 600 });
    tool_call_update(
        &writer,
        "toolu_wait",
        None,
        Some("in_progress"),
        Some(input),
        None,
    )
    .await;
    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));

    // With no input either: the agent says it is running.
    let (store, session, writer) = running_session();
    tool_call(
        &writer,
        "compact",
        "Compact conversation",
        "in_progress",
        None,
    )
    .await;
    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));
}

/// A call whose ACP metadata has not been written yet has nothing to be
/// judged by, and blocks.
#[tokio::test]
async fn a_call_row_with_no_status_blocks() {
    let (store, session, writer) = running_session();
    writer.record_tool_call("toolu_new", "Terminal", None).await;

    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));
}

/// A result answers the call it names and no other: of two parallel calls,
/// the one still running blocks even though a result came after it.
#[tokio::test]
async fn a_result_answers_only_its_own_call() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "run both");
    for id in ["toolu_a", "toolu_b"] {
        tool_call(&writer, id, "Terminal", "pending", None).await;
        let input = json!({ "command": id });
        tool_call_update(&writer, id, None, None, Some(input), None).await;
    }
    writer.record_tool_result("toolu_b", "done").await;
    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));

    writer.record_tool_result("toolu_a", "done").await;
    assert_eq!(blocker(&store, &session), None);
}

/// Goose announces a call with its input already in place, so a Goose call
/// is never taken for a bare announcement.
///
/// The values are those of the first `session/update` Goose 1.57.0 sent for
/// a shell call, recorded from `goose acp` on 2026-11-26. The frame names no
/// status; the driver records the protocol's default, `pending`
/// (`goose_announces_a_tool_call_with_its_input` in `acp-client` holds the
/// frame itself to that).
#[tokio::test]
async fn a_goose_tool_call_blocks_from_its_first_announcement() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "run the probe");
    tool_call(
        &writer,
        "call_9917758716ed4c26a4534bbf6b8e753a",
        "shell · echo staged-probe",
        "pending",
        Some(json!({ "command": "echo staged-probe" })),
    )
    .await;

    let rows = store.get_session_messages(&session.id).unwrap();
    assert_eq!(rows[1].acp.acp_event_kind.as_deref(), Some("tool_call"));
    assert_eq!(blocker(&store, &session), Some(PENDING_TOOL_CALL_REASON));
}

/// The last turn of a session that stayed paused for a day: a long run of
/// finished shell calls, two announcements cut off by a dropped stream that
/// the CLI retried under new ids, and the retried calls finishing before
/// the request that failed for good.
async fn turn_with_cut_off_announcements(store: &Store, session: &Session, writer: &MessageWriter) {
    user_message(store, session, "audit the channel pages");
    finished_claude_call(writer, "toolu_01JKCSD1", "git diff main -- lib").await;
    finished_claude_call(writer, "toolu_01XHG626", "flutter test test/features").await;
    tool_call(writer, "toolu_0152Ldfh", "Terminal", "pending", None).await;
    tool_call(writer, "toolu_01SxMSsw", "Terminal", "pending", None).await;
    finished_claude_call(writer, "toolu_012rPV5f", "uptime").await;
    finished_claude_call(
        writer,
        "toolu_01EFbPv1",
        "xcrun simctl io booted screenshot",
    )
    .await;
}

fn stored_state(store: &Store, session_id: &str) -> RateLimitAutoRecovery {
    let session = store.get_session(session_id).unwrap().unwrap();
    auto_recovery_from_metadata(session.provider_metadata.as_ref())
        .expect("a paused row carries retry bookkeeping")
}

fn pause(store: &Store, session_id: &str, kind: Option<&str>, now: i64) {
    assert!(pause_for_rate_limit(
        store,
        None,
        session_id,
        Some("Internal error: API Error: Unable to connect to API (ECONNREFUSED)"),
        None,
        kind,
        now,
    )
    .unwrap());
}

/// What a build that counted rows stored for a pause with an unanswered
/// tool call row in its turn.
fn store_tool_call_block(store: &Store, session_id: &str, attempt: u32, paused_at: i64) {
    let blocked = RateLimitAutoRecovery {
        attempt,
        max_attempts: MAX_AUTO_RETRY_ATTEMPTS,
        next_retry_at: None,
        first_limited_at: paused_at,
        updated_at: paused_at,
        gave_up_at: None,
        unsafe_to_auto_resume: true,
        reason: Some(PENDING_TOOL_CALL_REASON.to_string()),
    };
    store
        .merge_session_provider_metadata(session_id, &metadata_for_state(&blocked))
        .unwrap();
    assert_eq!(stored_state(store, session_id), blocked);
}

fn paused_row(store: &Store, session_id: &str) -> Session {
    store
        .get_rate_limited_paused_sessions()
        .unwrap()
        .into_iter()
        .find(|session| session.id == session_id)
        .expect("the session is paused")
}

#[tokio::test]
async fn a_network_pause_with_cut_off_announcements_waits_for_the_gate() {
    let (store, session, writer) = running_session();
    turn_with_cut_off_announcements(&store, &session, &writer).await;

    pause(&store, &session.id, Some(NETWORK_PAUSE_KIND), 10_000);

    let state = stored_state(&store, &session.id);
    assert!(!state.unsafe_to_auto_resume);
    assert_eq!(state.reason.as_deref(), Some("network_wait"));
    assert_eq!(state.next_retry_at, Some(10_000));
    assert!(is_due(&state, 10_000));
}

/// A call that was running when the network failed still keeps the pause
/// manual-only.
#[tokio::test]
async fn a_network_pause_with_a_running_call_stays_manual() {
    let (store, session, writer) = running_session();
    turn_with_cut_off_announcements(&store, &session, &writer).await;
    tool_call(&writer, "toolu_run", "Terminal", "pending", None).await;
    let input = json!({ "command": "./deploy.sh" });
    tool_call_update(&writer, "toolu_run", None, None, Some(input), None).await;

    pause(&store, &session.id, Some(NETWORK_PAUSE_KIND), 10_000);

    let state = stored_state(&store, &session.id);
    assert!(state.unsafe_to_auto_resume);
    assert_eq!(state.reason.as_deref(), Some(PENDING_TOOL_CALL_REASON));
    assert_eq!(state.next_retry_at, None);
}

/// A row an earlier build marked manual-only over cut-off announcements is
/// admitted on the next tick, as the gate's probe, and its bookkeeping says
/// it is waiting for the network.
#[tokio::test]
async fn a_stored_block_over_cut_off_announcements_is_released_on_the_next_tick() {
    let (store, session, writer) = running_session();
    turn_with_cut_off_announcements(&store, &session, &writer).await;
    pause(&store, &session.id, Some(NETWORK_PAUSE_KIND), 10_000);
    store_tool_call_block(&store, &session.id, 0, 10_000);
    let scheduler = RateLimitScheduler::new();

    let tick_at = 10_000 + DAY_MS + 5_000;
    let admission = admit_for_resume(
        &scheduler,
        &store,
        &paused_row(&store, &session.id),
        tick_at,
    )
    .expect("the released row is due");

    assert!(admission.probe);
    assert_eq!(admission.state.reason.as_deref(), Some("network_wait"));
    let state = stored_state(&store, &session.id);
    assert_eq!(state, admission.state);
    assert!(!state.unsafe_to_auto_resume);
    assert_eq!(state.attempt, 0);
    assert_eq!(state.next_retry_at, Some(tick_at));
}

/// A stored block whose call really may have been running is left as it
/// is, and its transcript is read once, not on every tick.
#[tokio::test]
async fn a_stored_block_over_a_running_call_stays() {
    let (store, session, writer) = running_session();
    user_message(&store, &session, "run the migration");
    tool_call(&writer, "toolu_run", "Terminal", "pending", None).await;
    let input = json!({ "command": "./migrate.sh" });
    tool_call_update(&writer, "toolu_run", None, None, Some(input), None).await;
    pause(&store, &session.id, Some(NETWORK_PAUSE_KIND), 10_000);
    let blocked = stored_state(&store, &session.id);
    assert_eq!(blocked.reason.as_deref(), Some(PENDING_TOOL_CALL_REASON));
    let scheduler = RateLimitScheduler::new();
    let row = paused_row(&store, &session.id);

    assert!(admit_for_resume(&scheduler, &store, &row, 20_000).is_none());
    assert_eq!(stored_state(&store, &session.id), blocked);

    // Nothing writes to a paused session's transcript. Were this row read
    // again, the result below would release it.
    writer.record_tool_result("toolu_run", "migrated").await;
    assert!(admit_for_resume(&scheduler, &store, &row, 35_000).is_none());
    assert_eq!(stored_state(&store, &session.id), blocked);

    // The next launch judges it again.
    let relaunched = RateLimitScheduler::new();
    assert!(admit_for_resume(&relaunched, &store, &row, 50_000).is_some());
}

/// An API-limit pause released after more than a day takes its next counted
/// attempt on a backoff: the time it sat manual-only does not count against
/// the 24 hour window.
#[tokio::test]
async fn a_released_api_limit_pause_starts_its_window_again() {
    let (store, session, writer) = running_session();
    turn_with_cut_off_announcements(&store, &session, &writer).await;
    pause(&store, &session.id, None, 10_000);
    store_tool_call_block(&store, &session.id, 2, 10_000);
    let scheduler = RateLimitScheduler::new();

    let tick_at = 10_000 + 2 * DAY_MS;
    let admission = admit_for_resume(
        &scheduler,
        &store,
        &paused_row(&store, &session.id),
        tick_at,
    );

    assert!(admission.is_none(), "its backoff is not due yet");
    let state = stored_state(&store, &session.id);
    assert!(!state.unsafe_to_auto_resume);
    assert_eq!(state.gave_up_at, None);
    assert_eq!(state.attempt, 3);
    assert_eq!(state.reason.as_deref(), Some("backoff"));
    assert_eq!(state.first_limited_at, tick_at);
    assert!(state
        .next_retry_at
        .is_some_and(|retry_at| retry_at > tick_at));
}
