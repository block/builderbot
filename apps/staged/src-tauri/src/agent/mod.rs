//! Agent abstraction layer.
//!
//! This module provides adapters between Staged's storage layer and the
//! acp-client crate's generic interfaces.

use std::collections::{HashMap, HashSet};

pub mod activity;
pub mod env_vars;
pub mod writer;

pub use acp_client::{discover_providers, AcpDriver, AcpProviderInfo, AgentDriver};

use crate::store::{MessageRole, SessionMessage, Store};

// Implement the acp_client::Store trait for our Store
#[async_trait::async_trait]
impl acp_client::Store for Store {
    /// Queued for the store's writer thread like the session's other writes
    /// (see `store::write_queue`), and awaited, so setup gets the result
    /// without its thread waiting on the store lock.
    ///
    /// A setup that gives up first (the step's deadline, a Stop, a lost
    /// transport) drops the request, and the id is not stored late: the
    /// queue skips a request nobody waits for, and the write asks again once
    /// it holds the write connection, since setup can give up while the
    /// writer thread waits for that. A request dropped after that, with the
    /// UPDATE under way, still stores the id.
    async fn set_agent_session_id(
        &self,
        session_id: &str,
        agent_session_id: &str,
    ) -> Result<(), String> {
        let session_id = session_id.to_string();
        let agent_session_id = agent_session_id.to_string();
        self.queued_cancellable(move |store, requester| {
            let stored =
                store.set_agent_session_id_if(&session_id, &agent_session_id, || !requester.gone());
            match stored {
                Ok(false) => log::info!(
                    "Session {session_id}: its setup gave up while the agent session id waited \
                     for the store's write connection; the id is not stored"
                ),
                // Too late to stop: the write had begun. Say so, since the
                // next run will ask the agent to load this id.
                Ok(true) if requester.gone() => log::warn!(
                    "Session {session_id}: its setup gave up while agent session id \
                     {agent_session_id} was being stored; the id is stored"
                ),
                _ => {}
            }
            stored
        })
        .await
        .and_then(|saved| saved)
        .map(|_stored| ())
        .map_err(|e| e.to_string())
    }

    fn get_session_messages(&self, session_id: &str) -> Result<Vec<(String, String)>, String> {
        self.get_session_messages(session_id)
            .map(|msgs| {
                msgs.into_iter()
                    .map(|m| (m.role.as_str().to_string(), m.content))
                    .collect()
            })
            .map_err(|e| e.to_string())
    }

    fn get_session_replay_boundaries(
        &self,
        session_id: &str,
    ) -> Result<Vec<acp_client::ReplayBoundary>, String> {
        self.get_session_replay_messages(session_id)
            .map(replay_boundaries_from_messages)
            .map_err(|e| e.to_string())
    }
}

// Re-export writer for backward compatibility
pub use activity::ActivityClock;
pub use writer::MessageWriter;
pub(crate) use writer::ShownConfigFallbacks;

fn replay_boundaries_from_messages(
    messages: Vec<SessionMessage>,
) -> Vec<acp_client::ReplayBoundary> {
    let duplicate_projection_message_ids = acp_message_projection_duplicate_ids(&messages);
    let mut boundaries: Vec<acp_client::ReplayBoundary> = Vec::new();
    let mut message_id_indexes: HashMap<String, usize> = HashMap::new();

    for message in messages {
        if duplicate_projection_message_ids.contains(&message.id) {
            continue;
        }

        if is_acp_message_chunk_with_id(&message) {
            let message_id = message.acp.acp_message_id.clone().unwrap_or_default();
            let content = acp_chunk_text(&message).unwrap_or_default();
            if let Some(index) = message_id_indexes.get(&message_id).copied() {
                boundaries[index].content.push_str(&content);
            } else {
                let index = boundaries.len();
                message_id_indexes.insert(message_id.clone(), index);
                boundaries.push(acp_client::ReplayBoundary {
                    role: message.role.as_str().to_string(),
                    content,
                    acp_message_id: Some(message_id),
                    acp_tool_call_id: None,
                    acp_tool_status: None,
                });
            }
            continue;
        }

        if is_hidden_acp_metadata(&message) || is_staged_authored_row(&message) {
            continue;
        }

        boundaries.push(acp_client::ReplayBoundary {
            role: message.role.as_str().to_string(),
            content: message.content,
            acp_message_id: message.acp.acp_message_id,
            acp_tool_call_id: message.acp.acp_tool_call_id,
            acp_tool_status: message.acp.acp_tool_status,
        });
    }

    boundaries
}

#[derive(Debug)]
struct AcpMessageChunkProjection {
    acp_message_id: String,
    role: String,
    content: String,
    first_chunk_row_id: i64,
    last_chunk_row_id: i64,
}

fn acp_message_projection_duplicate_ids(messages: &[SessionMessage]) -> HashSet<i64> {
    let projections = acp_message_chunk_projections(messages);
    let mut duplicate_ids = HashSet::new();

    for projection in projections {
        if let Some(id) =
            find_visible_projection_duplicate_id(messages, &projection, &duplicate_ids)
        {
            duplicate_ids.insert(id);
        }
    }

    duplicate_ids
}

fn acp_message_chunk_projections(messages: &[SessionMessage]) -> Vec<AcpMessageChunkProjection> {
    let mut projections: Vec<AcpMessageChunkProjection> = Vec::new();
    let mut projection_indexes: HashMap<String, usize> = HashMap::new();

    for message in messages
        .iter()
        .filter(|message| is_acp_message_chunk_with_id(message))
    {
        let message_id = message.acp.acp_message_id.clone().unwrap_or_default();
        let content = acp_chunk_text(message).unwrap_or_default();
        if let Some(index) = projection_indexes.get(&message_id).copied() {
            projections[index].content.push_str(&content);
            projections[index].last_chunk_row_id = message.id;
        } else {
            projection_indexes.insert(message_id.clone(), projections.len());
            projections.push(AcpMessageChunkProjection {
                acp_message_id: message_id,
                role: message.role.as_str().to_string(),
                content,
                first_chunk_row_id: message.id,
                last_chunk_row_id: message.id,
            });
        }
    }

    projections
}

fn find_visible_projection_duplicate_id(
    messages: &[SessionMessage],
    projection: &AcpMessageChunkProjection,
    used_message_ids: &HashSet<i64>,
) -> Option<i64> {
    if let Some(message) = messages.iter().find(|message| {
        is_visible_assistant_or_user(message)
            && !used_message_ids.contains(&message.id)
            && message.role.as_str() == projection.role.as_str()
            && message.acp.acp_message_id.as_deref() == Some(projection.acp_message_id.as_str())
    }) {
        return Some(message.id);
    }

    if projection.content.is_empty() {
        return None;
    }

    find_visible_projection_duplicate_by_content(messages, projection, used_message_ids)
}

fn find_visible_projection_duplicate_by_content(
    messages: &[SessionMessage],
    projection: &AcpMessageChunkProjection,
    used_message_ids: &HashSet<i64>,
) -> Option<i64> {
    let candidates = messages.iter().filter(|message| {
        is_visible_assistant_or_user(message)
            && !used_message_ids.contains(&message.id)
            && message.role.as_str() == projection.role.as_str()
            && message.content == projection.content
    });

    let mut inside_span: Option<&SessionMessage> = None;
    let mut preceding: Option<&SessionMessage> = None;
    let mut following: Option<&SessionMessage> = None;

    for message in candidates {
        if message.id < projection.first_chunk_row_id {
            if match preceding {
                Some(current) => message.id > current.id,
                None => true,
            } {
                preceding = Some(message);
            }
        } else if message.id <= projection.last_chunk_row_id {
            if match inside_span {
                Some(current) => message.id < current.id,
                None => true,
            } {
                inside_span = Some(message);
            }
        } else if match following {
            Some(current) => message.id < current.id,
            None => true,
        } {
            following = Some(message);
        }
    }

    inside_span
        .or(preceding)
        .or(following)
        .map(|message| message.id)
}

fn is_visible_assistant_or_user(message: &SessionMessage) -> bool {
    matches!(message.role, MessageRole::Assistant | MessageRole::User)
        && !is_hidden_acp_metadata(message)
}

fn is_hidden_acp_metadata(message: &SessionMessage) -> bool {
    message.content.is_empty() && message.acp.acp_event_kind.is_some()
}

/// Whether a visible row was written by Staged rather than streamed from the
/// agent. Such a row is real transcript content, but the agent cannot reproduce
/// it on `session/load`, so it must not become a replay boundary: the match
/// cursor advances only past boundaries the replay reproduces, and one that can
/// never match would stall it for the rest of the session.
///
/// It is not something the agent said either, so a reader that wants the
/// agent's own words steps over it too (`project_mcp`'s `output`).
pub(crate) fn is_staged_authored_row(message: &SessionMessage) -> bool {
    matches!(
        message.acp.acp_event_kind.as_deref(),
        Some(writer::CONFIG_OPTION_FALLBACK_EVENT | writer::KEPT_WORK_NOTE_EVENT)
    )
}

fn is_acp_message_chunk_with_id(message: &SessionMessage) -> bool {
    matches!(
        message.acp.acp_event_kind.as_deref(),
        Some("agent_message_chunk" | "user_message_chunk")
    ) && message.acp.acp_message_id.is_some()
}

fn acp_chunk_text(message: &SessionMessage) -> Option<String> {
    message
        .acp
        .acp_content
        .as_ref()?
        .get("content")?
        .get("text")?
        .as_str()
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::AcpMessageMetadata;

    fn message(
        id: i64,
        role: MessageRole,
        content: &str,
        acp: AcpMessageMetadata,
    ) -> SessionMessage {
        SessionMessage {
            id,
            session_id: "session-1".to_string(),
            role,
            content: content.to_string(),
            created_at: id,
            image_ids: vec![],
            acp,
        }
    }

    fn acp_text_chunk(event_kind: &str, message_id: &str, text: &str) -> AcpMessageMetadata {
        AcpMessageMetadata {
            acp_event_kind: Some(event_kind.to_string()),
            acp_message_id: Some(message_id.to_string()),
            acp_content: Some(serde_json::json!({
                "content": {"type": "text", "text": text}
            })),
            ..Default::default()
        }
    }

    /// The step that stores a fresh session's agent id gives up (its
    /// deadline, a Stop, a lost transport) while the writer thread has the
    /// job and is waiting for the write connection behind another thread.
    /// The id must not be stored once the connection is free: setup was
    /// abandoned and the agent released without a prompt, so a stored id
    /// would make the next run send `session/load` for a conversation the
    /// agent never kept.
    #[tokio::test]
    async fn an_id_whose_setup_gave_up_during_the_lock_wait_is_not_stored() {
        let store = std::sync::Arc::new(Store::in_memory().unwrap());
        let session = crate::store::Session::new_running("prompt", std::path::Path::new("/tmp"));
        store.create_session(&session).unwrap();
        let agent_id = |store: &Store| {
            store
                .get_session(&session.id)
                .unwrap()
                .and_then(|session| session.agent_id)
        };

        let held = store.hold_connection();
        let mut request = Box::pin(acp_client::Store::set_agent_session_id(
            &*store,
            &session.id,
            "never-prompted",
        ));
        // Poll it once, which queues the job, as the setup step does.
        tokio::select! {
            biased;
            _ = &mut request => panic!("the id cannot be stored while the connection is held"),
            _ = std::future::ready(()) => {}
        }
        // The writer thread has started the job and is on the connection
        // lock with it: it is past the queue's own check of the requester.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while store.connection_waiters() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the writer thread never reached the write connection"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        // What a setup step's timeout does to the request.
        drop(request);
        drop(held);
        store.flush_writes().await;

        assert_eq!(agent_id(&store), None);

        // A request that is waited for still stores its id.
        acp_client::Store::set_agent_session_id(&*store, &session.id, "prompted")
            .await
            .unwrap();
        assert_eq!(agent_id(&store).as_deref(), Some("prompted"));
    }

    #[test]
    fn replay_boundaries_coalesce_acp_message_chunks_by_message_id() {
        let boundaries = replay_boundaries_from_messages(vec![
            message(1, MessageRole::Assistant, "hello world", Default::default()),
            message(
                2,
                MessageRole::Assistant,
                "",
                acp_text_chunk("agent_message_chunk", "msg-1", "hello "),
            ),
            message(
                3,
                MessageRole::Assistant,
                "",
                acp_text_chunk("agent_message_chunk", "msg-1", "world"),
            ),
            message(
                4,
                MessageRole::ToolCall,
                "Read file",
                AcpMessageMetadata {
                    acp_tool_call_id: Some("tool-1".to_string()),
                    acp_tool_status: Some("in_progress".to_string()),
                    ..Default::default()
                },
            ),
        ]);

        assert_eq!(boundaries.len(), 2);
        assert_eq!(boundaries[0].role, "assistant");
        assert_eq!(boundaries[0].content, "hello world");
        assert_eq!(boundaries[0].acp_message_id.as_deref(), Some("msg-1"));
        assert_eq!(boundaries[1].role, "tool_call");
        assert_eq!(boundaries[1].acp_tool_call_id.as_deref(), Some("tool-1"));
        // An attach's catch-up tells a call still running from a finished one
        // by it.
        assert_eq!(
            boundaries[1].acp_tool_status.as_deref(),
            Some("in_progress")
        );
    }

    /// The model-fallback notice is real transcript content, but Staged wrote
    /// it — no `session/load` replay will ever reproduce it, so leaving it in
    /// the boundary list would stall the match cursor on it forever.
    #[test]
    fn replay_boundaries_skip_staged_authored_config_fallback_notices() {
        let boundaries = replay_boundaries_from_messages(vec![
            message(1, MessageRole::User, "do the thing", Default::default()),
            message(
                2,
                MessageRole::Assistant,
                "Selected model claude-fable-5[1m] was not available, falling back to \
                 claude-fable-5-1[1m] (Fable).",
                AcpMessageMetadata {
                    acp_event_kind: Some(writer::CONFIG_OPTION_FALLBACK_EVENT.to_string()),
                    ..Default::default()
                },
            ),
            message(3, MessageRole::Assistant, "done", Default::default()),
        ]);

        assert_eq!(boundaries.len(), 2);
        assert_eq!(boundaries[0].role, "user");
        assert_eq!(boundaries[1].content, "done");
    }

    /// The same for the note that says where Staged kept work it took out
    /// of the branch worktree: it sits in the transcript between two of the
    /// agent's turns, and the turn after it has to load the conversation.
    #[test]
    fn replay_boundaries_skip_staged_authored_kept_work_notes() {
        let boundaries = replay_boundaries_from_messages(vec![
            message(1, MessageRole::User, "do the thing", Default::default()),
            message(
                2,
                MessageRole::Assistant,
                "A note from Staged, not from the agent, about work it kept while landing \
                 this session's commits.",
                AcpMessageMetadata {
                    acp_event_kind: Some(writer::KEPT_WORK_NOTE_EVENT.to_string()),
                    ..Default::default()
                },
            ),
            message(3, MessageRole::Assistant, "done", Default::default()),
        ]);

        assert_eq!(boundaries.len(), 2);
        assert_eq!(boundaries[0].role, "user");
        assert_eq!(boundaries[1].content, "done");
    }

    #[test]
    fn replay_boundaries_keep_later_visible_rows_with_repeated_chunk_content() {
        let boundaries = replay_boundaries_from_messages(vec![
            message(1, MessageRole::Assistant, "repeat", Default::default()),
            message(
                2,
                MessageRole::Assistant,
                "",
                acp_text_chunk("agent_message_chunk", "msg-1", "repeat"),
            ),
            message(3, MessageRole::Assistant, "repeat", Default::default()),
        ]);

        assert_eq!(boundaries.len(), 2);
        assert_eq!(boundaries[0].content, "repeat");
        assert_eq!(boundaries[0].acp_message_id.as_deref(), Some("msg-1"));
        assert_eq!(boundaries[1].content, "repeat");
        assert_eq!(boundaries[1].acp_message_id, None);
    }

    #[test]
    fn replay_boundaries_keep_earlier_visible_rows_with_repeated_chunk_content() {
        let boundaries = replay_boundaries_from_messages(vec![
            message(1, MessageRole::Assistant, "repeat", Default::default()),
            message(2, MessageRole::Assistant, "repeat", Default::default()),
            message(
                3,
                MessageRole::Assistant,
                "",
                acp_text_chunk("agent_message_chunk", "msg-1", "repeat"),
            ),
        ]);

        assert_eq!(boundaries.len(), 2);
        assert_eq!(boundaries[0].content, "repeat");
        assert_eq!(boundaries[0].acp_message_id, None);
        assert_eq!(boundaries[1].content, "repeat");
        assert_eq!(boundaries[1].acp_message_id.as_deref(), Some("msg-1"));
    }

    #[test]
    fn replay_boundaries_prefer_acp_message_id_for_visible_projection() {
        let boundaries = replay_boundaries_from_messages(vec![
            message(
                1,
                MessageRole::Assistant,
                "repeat",
                AcpMessageMetadata {
                    acp_message_id: Some("msg-1".to_string()),
                    ..Default::default()
                },
            ),
            message(2, MessageRole::Assistant, "repeat", Default::default()),
            message(
                3,
                MessageRole::Assistant,
                "",
                acp_text_chunk("agent_message_chunk", "msg-1", "repeat"),
            ),
        ]);

        assert_eq!(boundaries.len(), 2);
        assert_eq!(boundaries[0].content, "repeat");
        assert_eq!(boundaries[0].acp_message_id, None);
        assert_eq!(boundaries[1].content, "repeat");
        assert_eq!(boundaries[1].acp_message_id.as_deref(), Some("msg-1"));
    }

    #[test]
    fn replay_boundaries_keep_visible_rows_without_acp_message_ids() {
        let boundaries = replay_boundaries_from_messages(vec![message(
            1,
            MessageRole::Assistant,
            "legacy assistant text",
            Default::default(),
        )]);

        assert_eq!(boundaries.len(), 1);
        assert_eq!(boundaries[0].role, "assistant");
        assert_eq!(boundaries[0].content, "legacy assistant text");
        assert_eq!(boundaries[0].acp_message_id, None);
    }

    #[test]
    fn replay_boundaries_keep_legacy_rows_in_mixed_sessions() {
        let boundaries = replay_boundaries_from_messages(vec![
            message(
                1,
                MessageRole::Assistant,
                "legacy assistant text",
                Default::default(),
            ),
            message(
                2,
                MessageRole::Assistant,
                "",
                acp_text_chunk("agent_message_chunk", "msg-2", "new assistant text"),
            ),
        ]);

        assert_eq!(boundaries.len(), 2);
        assert_eq!(boundaries[0].content, "legacy assistant text");
        assert_eq!(boundaries[0].acp_message_id, None);
        assert_eq!(boundaries[1].content, "new assistant text");
        assert_eq!(boundaries[1].acp_message_id.as_deref(), Some("msg-2"));
    }

    #[test]
    fn replay_boundaries_keep_a_background_continuation_out_of_the_turn_it_followed() {
        // Text streamed while the session was held open for background work
        // lands on its own ACP message id, so resuming the session replays two
        // messages instead of one run-on assistant turn.
        let continuation_id = "background-continuation-1";
        let boundaries = replay_boundaries_from_messages(vec![
            message(
                1,
                MessageRole::Assistant,
                "build running",
                Default::default(),
            ),
            message(
                2,
                MessageRole::Assistant,
                "",
                acp_text_chunk("agent_message_chunk", "msg-1", "build running"),
            ),
            message(
                3,
                MessageRole::Assistant,
                "build finished",
                Default::default(),
            ),
            message(
                4,
                MessageRole::Assistant,
                "",
                AcpMessageMetadata {
                    acp_origin: Some("background-continuation:task-notification".to_string()),
                    ..acp_text_chunk("agent_message_chunk", continuation_id, "build finished")
                },
            ),
        ]);

        assert_eq!(
            boundaries.len(),
            2,
            "the continuation must not coalesce into the turn: {boundaries:?}"
        );
        assert_eq!(boundaries[0].content, "build running");
        assert_eq!(boundaries[0].acp_message_id.as_deref(), Some("msg-1"));
        assert_eq!(boundaries[1].content, "build finished");
        assert_eq!(
            boundaries[1].acp_message_id.as_deref(),
            Some(continuation_id)
        );
    }
}
