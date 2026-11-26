//! `session/update` frames recorded from real agents, and what the driver
//! records for them.

use super::super::{live_action_for_update, LiveAction};
use agent_client_protocol::schema::v1::SessionNotification;

/// The params of the first `session/update` Goose 1.57.0 sent for a shell
/// call, recorded from `goose acp` on 2026-11-26. `_meta.goose` also carried
/// the message's `created`, `messageId` and `inference`, left out here.
const GOOSE_FIRST_TOOL_CALL: &str = r#"{
    "sessionId": "20261126_1",
    "update": {
        "sessionUpdate": "tool_call",
        "toolCallId": "call_9917758716ed4c26a4534bbf6b8e753a",
        "title": "shell · echo staged-probe",
        "rawInput": {"command": "echo staged-probe"},
        "_meta": {"goose": {"toolCall": {"toolName": "shell", "extensionName": "developer"}}}
    }
}"#;

/// Goose announces a tool call once, with its input and no status. The
/// driver records it as a `pending` `tool_call` that carries its input,
/// which is what tells it apart from the Claude bridge's announcement of a
/// call whose input has not arrived (Staged's auto-resume reads the two
/// differently: `resume_blocker.rs`).
#[test]
fn goose_announces_a_tool_call_with_its_input() {
    let notification: SessionNotification =
        serde_json::from_str(GOOSE_FIRST_TOOL_CALL).expect("the recorded frame parses");

    let LiveAction::RecordToolCall {
        id,
        title,
        raw_input,
        metadata,
    } = live_action_for_update(&notification.update)
    else {
        panic!("a tool_call update records a tool call");
    };

    let input = serde_json::json!({"command": "echo staged-probe"});
    assert_eq!(id, "call_9917758716ed4c26a4534bbf6b8e753a");
    assert_eq!(title, "shell · echo staged-probe");
    assert_eq!(raw_input.as_ref(), Some(&input));
    assert_eq!(metadata.event_kind.as_deref(), Some("tool_call"));
    assert_eq!(metadata.tool_status.as_deref(), Some("pending"));
    assert_eq!(metadata.raw_input.as_ref(), Some(&input));
}
