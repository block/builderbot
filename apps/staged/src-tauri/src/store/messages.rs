//! Session message CRUD operations.

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};

use super::models::{AcpMessageMetadata, MessageRole, SessionMessage};
use super::tool_bodies::{is_settled_tool_status, project_tool_bodies};
use super::tool_image_settle::SettlingBodies;
use super::tool_images::project_tool_images;
use super::{now_timestamp, Store, StoreError};

const SESSION_MESSAGE_COLUMNS: &str = "id, session_id, role, content, created_at, image_ids,
    acp_event_kind, acp_protocol_version, acp_agent_capabilities, acp_auth_methods,
    acp_agent_info, acp_message_id, acp_tool_call_id, acp_tool_kind, acp_tool_status,
    acp_raw_input, acp_raw_output, acp_content, acp_locations, acp_usage,
    acp_session_info, acp_config_options, acp_session_mode_state, acp_origin";
pub(super) const VISIBLE_MESSAGE_FILTER: &str = "NOT (content = '' AND acp_event_kind IS NOT NULL)";
/// Assistant replies the chat shows (empty ACP rows never render): what
/// [`Store::count_assistant_messages_after`] counts and what a note row's chat
/// button compares against.
pub(super) const VISIBLE_ASSISTANT_FILTER: &str =
    "role = 'assistant' AND NOT (content = '' AND acp_event_kind IS NOT NULL)";
/// ACP event kind of a visible transcript row Staged authored itself and did
/// not receive from the agent: the announcement that a pinned config value
/// was unavailable and a substitute was applied. Rows carrying it are left
/// out of replay boundaries (see `agent::replay_boundaries_from_messages`).
///
/// Defined here, beside [`AUTHORED_EVENT_KINDS`], and re-exported by
/// `agent::writer`, which writes the rows: the writer's kind and the list's
/// entry are this one constant.
pub const CONFIG_OPTION_FALLBACK_EVENT: &str = "config_option_fallback";
/// ACP event kind of the other visible row Staged authors: the note that
/// says where work is that Staged took out of a worktree and kept under a
/// ref while it landed an independent commit session
/// (`session_runner::integration`). Left out of replay boundaries for the
/// same reason, and defined here and re-exported by `agent::writer` for the
/// same reason too.
pub const KEPT_WORK_NOTE_EVENT: &str = "independent_kept_work";
/// The event kinds a reply the chat shows may carry: the ones
/// [`Store::add_authored_session_message`] and
/// [`Store::add_authored_session_message_once`] accept, and the only ones
/// [`Store::update_message_acp_metadata`] will put on such a row.
///
/// A reply the chat shows ([`VISIBLE_ASSISTANT_FILTER`]) has no event kind,
/// which is the agent's text, or one of these, which is a notice Staged
/// wrote. Every other assistant row with an event kind goes in with empty
/// content ([`Store::add_acp_metadata_message_with_role`]) and never renders.
/// (Tool rows gain an event kind and keep their content, and are not
/// assistant rows.)
///
/// [`session_chat_activity_sql`] finds a session's newest reply by looking
/// under no event kind and under each of these, so a kind missing from here
/// would be a reply the chat button never hears of. That is why the insert
/// refuses one, and why the update refuses to give one to a reply.
pub(super) const AUTHORED_EVENT_KINDS: [&str; 2] =
    [CONFIG_OPTION_FALLBACK_EVENT, KEPT_WORK_NOTE_EVENT];
/// A row of the agent's own output for a turn: text, a tool call or its
/// result, a plan, or the turn's response. Hidden rows tagged with an
/// `acp_origin` and the rows a connection writes before it sends the prompt
/// are left out.
const AGENT_OUTPUT_FILTER: &str = "acp_origin IS NULL
    AND (role IN ('tool_call', 'tool_result')
         OR (role = 'assistant'
             AND (acp_event_kind IS NULL
                  OR acp_event_kind IN ('agent_message_chunk', 'plan_update',
                                        'response_result', 'prompt_response'))))";
/// The rows only an answer from the agent's model provider produces: a tool
/// call, the turn's prompt response, or a result the agent did not mark as
/// an error. The alternatives of an `OR`; the caller adds the session, the
/// time and `acp_origin IS NULL`.
const PROVIDER_ANSWER_ROWS: &str = "role = 'tool_call'
    OR (role = 'assistant' AND acp_event_kind = 'prompt_response')
    OR (role = 'assistant' AND acp_event_kind = 'response_result'
        AND CASE WHEN json_valid(acp_content)
                 THEN json_extract(acp_content, '$.is_error') = 0
                 ELSE 0 END)";
/// ACP rows the transcript needs on top of [`Store::get_session_messages`]:
/// hidden rows of the kinds the frontend reads (`acpTranscript.ts`,
/// `acpConfigMetadata.ts`), plus visible tool rows still in flight — the
/// writer mutates those in place, so the poll re-reads them by id until they
/// settle. Everything else (`agent_message_chunk`, `usage_update`,
/// `session_info_update`, settled visible tool rows, …) stays in the table
/// for replay but is not shipped to the UI; chunk rows alone are ~90% of a
/// long session's ACP rows, and settled tool rows duplicate the visible
/// transcript byte for byte.
const TRANSCRIPT_METADATA_FILTER: &str = "(
    (content = '' AND acp_event_kind IN (
        'tool_call', 'tool_call_update', 'plan_update', 'available_commands_update',
        'config_options_update', 'pikchr_session_started'))
    OR (content != '' AND acp_event_kind IN ('tool_call', 'tool_call_update')
        AND COALESCE(acp_tool_status, '') NOT IN (
            'completed', 'succeeded', 'success', 'failed', 'error', 'cancelled', 'canceled'))
)";
/// The event kinds of the hidden rows [`TRANSCRIPT_METADATA_FILTER`] ships:
/// the only metadata inserts the session feed is told about. The rest are
/// written for replay and read by nothing in the UI, and chunk rows alone are
/// a large share of a turn's inserts.
/// `metadata_inserts_are_marked_exactly_when_the_transcript_reads_them` holds
/// this list to the filter.
const TRANSCRIPT_HIDDEN_EVENT_KINDS: [&str; 6] = [
    "tool_call",
    "tool_call_update",
    "plan_update",
    "available_commands_update",
    "config_options_update",
    "pikchr_session_started",
];

/// Which slice of the visible transcript [`Store::get_session_messages_window`]
/// returns. `limit` keeps only the newest rows (still delivered oldest first);
/// `before_id` restricts the query to rows older than a loaded one, which is
/// how the UI pages backwards from the window it opened with. Both unset is
/// the whole transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranscriptWindow {
    pub limit: Option<u32>,
    pub before_id: Option<i64>,
}

impl TranscriptWindow {
    pub const ALL: Self = Self {
        limit: None,
        before_id: None,
    };
}

/// Parse a JSON array string into a Vec<String>, returning an empty vec on
/// NULL or invalid JSON.
pub(super) fn parse_image_ids(raw: Option<String>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
}

fn parse_json_value(raw: Option<String>) -> Option<serde_json::Value> {
    raw.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
}

fn json_column(value: Option<&serde_json::Value>) -> Option<String> {
    value.and_then(|v| serde_json::to_string(v).ok())
}

pub(super) fn image_ids_json(image_ids: &[String]) -> Option<String> {
    if image_ids.is_empty() {
        None
    } else {
        Some(serde_json::to_string(image_ids).unwrap())
    }
}

/// The visible-transcript query for a [`TranscriptWindow`]; positional
/// placeholders in the order [`session_messages_window_params`] binds them.
pub(super) fn session_messages_window_sql(window: &TranscriptWindow) -> String {
    let before_filter = if window.before_id.is_some() {
        " AND id < ?"
    } else {
        ""
    };
    let (order, limit_clause) = if window.limit.is_some() {
        ("DESC", " LIMIT ?")
    } else {
        ("ASC", "")
    };
    format!(
        "SELECT {SESSION_MESSAGE_COLUMNS}
         FROM session_messages
         WHERE session_id = ? AND {VISIBLE_MESSAGE_FILTER}{before_filter}
         ORDER BY id {order}{limit_clause}"
    )
}

pub(super) fn session_messages_window_params<'a>(
    session_id: &'a &str,
    window: &'a TranscriptWindow,
) -> Vec<&'a dyn rusqlite::ToSql> {
    let mut query_params: Vec<&dyn rusqlite::ToSql> = vec![session_id];
    if let Some(before_id) = &window.before_id {
        query_params.push(before_id);
    }
    if let Some(limit) = &window.limit {
        query_params.push(limit);
    }
    query_params
}

fn session_message_from_row(row: &Row<'_>) -> rusqlite::Result<SessionMessage> {
    let role_str: String = row.get(2)?;
    let image_ids_raw: Option<String> = row.get(5)?;
    Ok(SessionMessage {
        id: row.get(0)?,
        session_id: row.get(1)?,
        role: MessageRole::parse(&role_str).unwrap_or(MessageRole::User),
        content: row.get(3)?,
        created_at: row.get(4)?,
        image_ids: parse_image_ids(image_ids_raw),
        acp: AcpMessageMetadata {
            acp_event_kind: row.get(6)?,
            acp_protocol_version: row.get(7)?,
            acp_agent_capabilities: parse_json_value(row.get(8)?),
            acp_auth_methods: parse_json_value(row.get(9)?),
            acp_agent_info: parse_json_value(row.get(10)?),
            acp_message_id: row.get(11)?,
            acp_tool_call_id: row.get(12)?,
            acp_tool_kind: row.get(13)?,
            acp_tool_status: row.get(14)?,
            acp_raw_input: parse_json_value(row.get(15)?),
            acp_raw_output: parse_json_value(row.get(16)?),
            acp_content: parse_json_value(row.get(17)?),
            acp_locations: parse_json_value(row.get(18)?),
            acp_usage: parse_json_value(row.get(19)?),
            acp_session_info: parse_json_value(row.get(20)?),
            acp_config_options: parse_json_value(row.get(21)?),
            acp_session_mode_state: parse_json_value(row.get(22)?),
            acp_origin: row.get(23)?,
        },
    })
}

/// [`session_message_from_row`] for the queries that feed the UI. For settled
/// tool rows only (in-flight rows ship whole): base64 image blocks in the ACP
/// output/content become `/api/tool-images` refs (see `tool_images.rs`), then
/// the large bodies become `/api/tool-bodies` markers (see `tool_bodies.rs`;
/// images first so the size judged is the size that would ship). Replay,
/// archive and initialization readers keep the raw row.
fn transcript_message_from_row(row: &Row<'_>) -> rusqlite::Result<SessionMessage> {
    let mut message = session_message_from_row(row)?;
    project_tool_images(&mut message);
    project_tool_bodies(&mut message);
    Ok(message)
}

/// [`Store::session_chat_activity`]. `?1` is the session id.
///
/// The timeline runs this once per note row, so it must not read the
/// session. It used to: `MAX(created_at)` over the session's replies reads
/// every row of the session to test it. Walking the session backwards by id
/// until the first reply is no fix either. A reply's row is written when the
/// reply starts and its `agent_message_chunk` rows follow it, so the newest
/// reply sits behind every chunk of itself: thousands of rows for the reply
/// that wrote a long note.
///
/// So the read goes through `idx_session_messages_acp_event`
/// (`session_id, acp_event_kind`), where a session's rows are grouped by
/// event kind and in id order within one. A reply has either no event kind
/// (the agent's text) or one of [`AUTHORED_EVENT_KINDS`] (Staged's own
/// notices). The statement takes the newest row by id under each, skipping
/// the chunks and the rest of the hidden rows without reading them, and
/// returns the later of those timestamps. Rows with no event kind also
/// include user and tool rows, so the first walk passes whichever of those
/// came after the last reply.
///
/// Newest by id, not by `created_at`: no index holds `created_at`, and id
/// order is the order rows were written in. The two agree unless the system
/// clock was set back between two replies of one session, since every row is
/// stamped from the clock as it is inserted (see `session_chat_activity_tests.rs`
/// for that case). Then this returns the newer reply's earlier stamp where
/// `MAX(created_at)` returned the older reply's later one.
pub(super) fn session_chat_activity_sql() -> String {
    let newest_reply_under = |kind_term: String| {
        format!(
            "SELECT * FROM (
               SELECT created_at FROM session_messages
               WHERE session_id = ?1 AND {kind_term} AND {VISIBLE_ASSISTANT_FILTER}
               ORDER BY id DESC LIMIT 1)"
        )
    };
    let candidates = std::iter::once("acp_event_kind IS NULL".to_string())
        .chain(
            AUTHORED_EVENT_KINDS
                .iter()
                .map(|kind| format!("acp_event_kind = '{kind}'")),
        )
        .map(newest_reply_under)
        .collect::<Vec<_>>()
        .join("\n             UNION ALL\n             ");
    format!(
        "SELECT
           (SELECT MAX(created_at) FROM (
             {candidates})),
           (SELECT chat_read_at FROM sessions WHERE id = ?1)"
    )
}

/// The refusal of an event kind that is not one of [`AUTHORED_EVENT_KINDS`],
/// made before a connection is taken and with nothing written.
fn require_authored_event_kind(event_kind: &str) -> Result<(), StoreError> {
    if AUTHORED_EVENT_KINDS.contains(&event_kind) {
        return Ok(());
    }
    Err(StoreError(format!(
        "\"{event_kind}\" is not an authored event kind: add it to \
         AUTHORED_EVENT_KINDS so the chat button's read finds its rows"
    )))
}

impl Store {
    pub fn add_session_message(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
    ) -> Result<i64, StoreError> {
        self.add_session_message_with_images(session_id, role, content, &[])
    }

    /// Insert a session message, optionally recording attached image IDs.
    ///
    /// Image IDs are stored as a JSON array string. An empty slice results
    /// in NULL (no image_ids column value).
    pub fn add_session_message_with_images(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
        image_ids: &[String],
    ) -> Result<i64, StoreError> {
        let conn = self.conn.lock().unwrap();
        let image_ids_json = image_ids_json(image_ids);
        conn.execute(
            "INSERT INTO session_messages (session_id, role, content, created_at, image_ids)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id,
                role.as_str(),
                content,
                now_timestamp(),
                image_ids_json
            ],
        )?;
        let message_id = conn.last_insert_rowid();
        self.mark_message_row(session_id, message_id);
        #[cfg(feature = "perf-harness")]
        crate::perf_harness::metrics::message_stored(content);
        Ok(message_id)
    }

    /// Insert a tool call or tool result row already tied to its ACP tool
    /// call.
    ///
    /// The id goes in with the row, not in an update after it: a session
    /// stream read between the two would hand a client a row it cannot tie
    /// to its call, and the transcript then shows the call twice or leaves
    /// the result to the nearest call (`assembleTools` in `acpTranscript.ts`).
    /// The rest of a call's ACP metadata follows through
    /// [`Self::update_message_acp_metadata`], as every later update of the
    /// call does.
    pub fn add_tool_session_message(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
        tool_call_id: &str,
    ) -> Result<i64, StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO session_messages
                 (session_id, role, content, created_at, acp_tool_call_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id,
                role.as_str(),
                content,
                now_timestamp(),
                tool_call_id
            ],
        )?;
        let message_id = conn.last_insert_rowid();
        self.mark_message_row(session_id, message_id);
        #[cfg(feature = "perf-harness")]
        crate::perf_harness::metrics::message_stored(content);
        Ok(message_id)
    }

    /// Insert a visible message that Staged itself authored, tagged with the
    /// ACP event kind that explains where it came from.
    ///
    /// Unlike [`Self::add_acp_metadata_message`] the row keeps its content, so
    /// it renders as ordinary transcript prose. The event kind is what lets
    /// replay-boundary construction tell it apart from text the agent actually
    /// produced — see `agent::replay_boundaries_from_messages`.
    ///
    /// `event_kind` must be one of [`AUTHORED_EVENT_KINDS`]; any other is an
    /// error and nothing is written.
    pub fn add_authored_session_message(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
        event_kind: &str,
    ) -> Result<i64, StoreError> {
        require_authored_event_kind(event_kind)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO session_messages (session_id, role, content, created_at, acp_event_kind)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id,
                role.as_str(),
                content,
                now_timestamp(),
                event_kind
            ],
        )?;
        let message_id = conn.last_insert_rowid();
        self.mark_message_row(session_id, message_id);
        Ok(message_id)
    }

    /// [`Self::add_authored_session_message`], unless the session already has
    /// a row of that kind with that very content. Returns the new row's id,
    /// or `None` when it was there already.
    ///
    /// For a note Staged may have reason to write more than once: the check
    /// and the insert are one statement, so two writers leave one row.
    ///
    /// `event_kind` must be one of [`AUTHORED_EVENT_KINDS`], as for
    /// [`Self::add_authored_session_message`].
    pub fn add_authored_session_message_once(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
        event_kind: &str,
    ) -> Result<Option<i64>, StoreError> {
        require_authored_event_kind(event_kind)?;
        let conn = self.conn.lock().unwrap();
        let inserted = conn.execute(
            "INSERT INTO session_messages (session_id, role, content, created_at, acp_event_kind)
             SELECT ?1, ?2, ?3, ?4, ?5
             WHERE NOT EXISTS (
                 SELECT 1 FROM session_messages
                 WHERE session_id = ?1 AND acp_event_kind = ?5 AND content = ?3
             )",
            params![
                session_id,
                role.as_str(),
                content,
                now_timestamp(),
                event_kind
            ],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        let message_id = conn.last_insert_rowid();
        self.mark_message_row(session_id, message_id);
        Ok(Some(message_id))
    }

    /// Insert a user message and atomically mark a claimed queued follow-up as sent.
    pub fn add_session_message_with_images_from_queue(
        &self,
        session_id: &str,
        role: MessageRole,
        content: &str,
        image_ids: &[String],
        queued_message_id: &str,
    ) -> Result<i64, StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let image_ids_json = image_ids_json(image_ids);
        tx.execute(
            "INSERT INTO session_messages (session_id, role, content, created_at, image_ids)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id,
                role.as_str(),
                content,
                now_timestamp(),
                image_ids_json
            ],
        )?;
        let message_id = tx.last_insert_rowid();
        let now = now_timestamp();
        let rows = tx.execute(
            "UPDATE queued_session_messages
             SET status = 'sent',
                 sent_message_id = ?1,
                 last_error = NULL,
                 updated_at = ?2
             WHERE id = ?3
               AND session_id = ?4
               AND status = 'sending'
               AND sent_message_id IS NULL",
            params![message_id, now, queued_message_id, session_id],
        )?;
        if rows != 1 {
            return Err(StoreError(format!(
                "Queued message is no longer claimed: {queued_message_id}"
            )));
        }
        tx.commit()?;
        self.mark_message_row(session_id, message_id);
        self.mark_session_queue(session_id);
        Ok(message_id)
    }

    /// The visible transcript, with tool-result images projected to refs.
    pub fn get_session_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionMessage>, StoreError> {
        self.get_session_messages_window(session_id, TranscriptWindow::ALL)
    }

    /// [`Self::get_session_messages`] restricted to a [`TranscriptWindow`].
    /// Rows come back in ascending id order whatever the window; a `limit`
    /// is applied from the newest row backwards.
    ///
    /// The limited query reads `idx_session_messages_session` in descending
    /// rowid order and the result is reversed here rather than in SQL: a
    /// subquery with an outer `ORDER BY id ASC` would sort through a temp
    /// B-tree, while the index already yields the newest-first order for
    /// free (pinned by `test_session_messages_window_query_plan`).
    pub fn get_session_messages_window(
        &self,
        session_id: &str,
        window: TranscriptWindow,
    ) -> Result<Vec<SessionMessage>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(&session_messages_window_sql(&window))?;
        let rows = stmt.query_map(
            &session_messages_window_params(&session_id, &window)[..],
            transcript_message_from_row,
        )?;
        let mut messages = rows.collect::<Result<Vec<_>, _>>()?;
        if window.limit.is_some() {
            messages.reverse();
        }
        Ok(messages)
    }

    /// Return visible transcript rows plus hidden ACP rows that can identify
    /// replay boundaries. This keeps resume matching on `session_messages`
    /// without exposing metadata-only rows to the legacy transcript path.
    pub fn get_session_replay_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionMessage>, StoreError> {
        let conn = self.read_conn();
        let sql = format!(
            "SELECT {SESSION_MESSAGE_COLUMNS}
             FROM session_messages
             WHERE session_id = ?1
               AND ({VISIBLE_MESSAGE_FILTER}
                    OR acp_message_id IS NOT NULL
                    OR acp_tool_call_id IS NOT NULL)
             ORDER BY id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![session_id], session_message_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Update the content of an existing message (used for streaming updates).
    pub fn update_message_content(&self, id: i64, content: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        // `RETURNING` hands back the session to mark without a second
        // statement. An id that matches no row returns none, and is no more
        // an error than it was as a plain `UPDATE`.
        let session_id: Option<String> = conn
            .query_row(
                "UPDATE session_messages SET content = ?1 WHERE id = ?2 RETURNING session_id",
                params![content, id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(session_id) = session_id {
            self.mark_message_row(&session_id, id);
        }
        #[cfg(feature = "perf-harness")]
        crate::perf_harness::metrics::message_stored(content);
        Ok(())
    }

    /// Attach ACP metadata to an existing session message without changing its
    /// legacy transcript projection. `None` fields preserve existing values.
    ///
    /// On the session feed this marks the metadata row, which is how a tool
    /// call's updates reach an open chat. It marks the message row as well
    /// when it gives a visible row a tool call id the row did not have: a
    /// client may hold the copy from the row's insert, which nothing ties to
    /// its call, and a frame's metadata rows do not replace its visible
    /// ones. Any other update of a visible row leaves the message row
    /// unmarked, so an in-flight call's row is not sent twice for each of
    /// its updates. [`Self::add_tool_session_message`] writes the id with
    /// the row, and then this never has to.
    ///
    /// When the row is settled once this is written, its images are moved
    /// out of `acp_raw_output` and `acp_content` into files (see
    /// `tool_image_settle.rs`): those of the bodies given here, and, if this
    /// is the update that settles the row, those of the bodies an earlier
    /// update left in it. A row that was already settled keeps the bodies it
    /// has.
    ///
    /// An event kind outside [`AUTHORED_EVENT_KINDS`] is not written to a
    /// reply the chat shows ([`VISIBLE_ASSISTANT_FILTER`]): the update is an
    /// error and the row is left exactly as it was. Such a row would stay in
    /// the chat and drop out of [`Self::session_chat_activity`], which looks
    /// for replies under no event kind and the authored ones only. Tool rows
    /// and hidden rows take any kind, as before.
    pub fn update_message_acp_metadata(
        &self,
        id: i64,
        metadata: &AcpMessageMetadata,
    ) -> Result<(), StoreError> {
        // The one kind of update that could take a reply out of the chat
        // button's read. Nothing about the row is known yet; the read under
        // the write connection below says whether it is a reply.
        let unlisted_kind = metadata
            .acp_event_kind
            .as_deref()
            .filter(|kind| !AUTHORED_EVENT_KINDS.contains(kind));
        let mut bodies = SettlingBodies::new(self.tool_image_dir.as_ref(), metadata);
        if is_settled_tool_status(metadata.acp_tool_status.as_deref()) {
            // The update says the row is settled, so the files are written
            // here, before the write connection is taken.
            bodies.move_supplied();
            // And those of a body it does not bring, which the row may hold
            // from an earlier update: read now, on a connection that is let
            // go before any file is written. The write below checks that
            // the row still holds what was read. A read that fails leaves
            // the work to the write.
            let wanted = bodies.wants_stored();
            if wanted.0 || wanted.1 {
                if let Ok(Some((output, content))) = self.unsettled_image_bodies(id, wanted) {
                    bodies.prepare_stored(output, content);
                }
            }
        }
        let raw_input = json_column(metadata.acp_raw_input.as_ref());
        let locations = json_column(metadata.acp_locations.as_ref());
        let usage = json_column(metadata.acp_usage.as_ref());
        let agent_capabilities = json_column(metadata.acp_agent_capabilities.as_ref());
        let auth_methods = json_column(metadata.acp_auth_methods.as_ref());
        let agent_info = json_column(metadata.acp_agent_info.as_ref());
        let session_info = json_column(metadata.acp_session_info.as_ref());
        let config_options = json_column(metadata.acp_config_options.as_ref());
        let session_mode_state = json_column(metadata.acp_session_mode_state.as_ref());

        let mut conn = self.conn.lock().unwrap();
        // Immediate, so the files are checked and the row written with no
        // sweep of unused files in between (see `tool_image_settle.rs`).
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // `RETURNING` sees the row as written, so what it was is read first,
        // under the same hold of the connection: whether it had a tool call
        // id, its status, and whether it is a reply the chat shows. The last
        // is one more column of the row this statement already read, not
        // another read. The `CASE` is there because SQLite evaluates both
        // sides of an `AND` in a result column: without it the filter would
        // load the content of every tool row to compare it with ''.
        let before: Option<(bool, Option<String>, bool)> = tx
            .query_row(
                &format!(
                    "SELECT acp_tool_call_id IS NULL, acp_tool_status,
                            CASE WHEN role = 'assistant'
                                 THEN {VISIBLE_ASSISTANT_FILTER} ELSE 0 END
                     FROM session_messages WHERE id = ?1"
                ),
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let (Some(kind), Some((_, _, true))) = (unlisted_kind, &before) {
            // Refused before anything is written: returning drops the
            // transaction, which rolls it back, and then the connection.
            // Nothing is logged here; the error is the caller's to report,
            // with the connection released.
            return Err(StoreError(format!(
                "message {id} is a reply the chat shows and cannot be given the event kind \
                 \"{kind}\": the chat button's read finds replies under no event kind and \
                 under AUTHORED_EVENT_KINDS only"
            )));
        }
        let gains_tool_call_id =
            metadata.acp_tool_call_id.is_some() && before.as_ref().is_some_and(|row| row.0);
        if let Some((_, status_before, _)) = &before {
            let was_settled = is_settled_tool_status(status_before.as_deref());
            let settled = match metadata.acp_tool_status.as_deref() {
                Some(status) => is_settled_tool_status(Some(status)),
                None => was_settled,
            };
            if settled {
                bodies.move_supplied();
                if !was_settled {
                    // Takes what was prepared above if the row is as it
                    // was read, and writes no file then.
                    bodies.move_stored(&tx, id)?;
                }
                // A body whose file cannot be kept goes in inline.
                let _ = bodies.confirm_files();
            }
        }
        let raw_output = bodies.output_json();
        let content = bodies.content_json();
        let written: Option<(String, bool)> = tx
            .query_row(
                &format!(
                    "UPDATE session_messages
                     SET acp_event_kind = COALESCE(?1, acp_event_kind),
                         acp_protocol_version = COALESCE(?2, acp_protocol_version),
                         acp_agent_capabilities = COALESCE(?3, acp_agent_capabilities),
                         acp_auth_methods = COALESCE(?4, acp_auth_methods),
                         acp_agent_info = COALESCE(?5, acp_agent_info),
                         acp_message_id = COALESCE(?6, acp_message_id),
                         acp_tool_call_id = COALESCE(?7, acp_tool_call_id),
                         acp_tool_kind = COALESCE(?8, acp_tool_kind),
                         acp_tool_status = COALESCE(?9, acp_tool_status),
                         acp_raw_input = COALESCE(?10, acp_raw_input),
                         acp_raw_output = COALESCE(?11, acp_raw_output),
                         acp_content = COALESCE(?12, acp_content),
                         acp_locations = COALESCE(?13, acp_locations),
                         acp_usage = COALESCE(?14, acp_usage),
                         acp_session_info = COALESCE(?15, acp_session_info),
                         acp_config_options = COALESCE(?16, acp_config_options),
                         acp_session_mode_state = COALESCE(?17, acp_session_mode_state),
                         acp_origin = COALESCE(?18, acp_origin)
                     WHERE id = ?19
                     RETURNING session_id, {VISIBLE_MESSAGE_FILTER}"
                ),
                params![
                    metadata.acp_event_kind.as_deref(),
                    metadata.acp_protocol_version.as_deref(),
                    agent_capabilities,
                    auth_methods,
                    agent_info,
                    metadata.acp_message_id.as_deref(),
                    metadata.acp_tool_call_id.as_deref(),
                    metadata.acp_tool_kind.as_deref(),
                    metadata.acp_tool_status.as_deref(),
                    raw_input,
                    raw_output,
                    content,
                    locations,
                    usage,
                    session_info,
                    config_options,
                    session_mode_state,
                    metadata.acp_origin.as_deref(),
                    id
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if written.is_some() {
            bodies.record_update(&tx, id)?;
        }
        tx.commit()?;
        if let Some((session_id, visible)) = written {
            self.mark_metadata_row(&session_id, id);
            if visible && gains_tool_call_id {
                self.mark_message_row(&session_id, id);
            }
        }
        Ok(())
    }

    /// Insert an ACP metadata-only row. Existing transcript reads hide these
    /// rows while keeping the raw ACP information in `session_messages`.
    pub fn add_acp_metadata_message(
        &self,
        session_id: &str,
        metadata: &AcpMessageMetadata,
    ) -> Result<i64, StoreError> {
        self.add_acp_metadata_message_with_role(session_id, MessageRole::Assistant, metadata)
    }

    /// Insert an ACP metadata-only row with an explicit role. This is used for
    /// hidden ACP events whose source role matters, such as user message chunks.
    ///
    /// A row inserted already settled has its images moved to files, as
    /// [`Self::update_message_acp_metadata`] does for a row that settles
    /// later. Any other insert is one statement, as before.
    pub fn add_acp_metadata_message_with_role(
        &self,
        session_id: &str,
        role: MessageRole,
        metadata: &AcpMessageMetadata,
    ) -> Result<i64, StoreError> {
        let mut bodies = SettlingBodies::new(self.tool_image_dir.as_ref(), metadata);
        if is_settled_tool_status(metadata.acp_tool_status.as_deref()) {
            bodies.move_supplied();
        }
        let raw_input = json_column(metadata.acp_raw_input.as_ref());
        let locations = json_column(metadata.acp_locations.as_ref());
        let usage = json_column(metadata.acp_usage.as_ref());
        let agent_capabilities = json_column(metadata.acp_agent_capabilities.as_ref());
        let auth_methods = json_column(metadata.acp_auth_methods.as_ref());
        let agent_info = json_column(metadata.acp_agent_info.as_ref());
        let session_info = json_column(metadata.acp_session_info.as_ref());
        let config_options = json_column(metadata.acp_config_options.as_ref());
        let session_mode_state = json_column(metadata.acp_session_mode_state.as_ref());

        let conn = self.conn.lock().unwrap();
        // Only a row with images in files needs more than the one statement:
        // the files are checked and the rows written together (see
        // `tool_image_settle.rs`).
        let tx = match bodies.has_images() {
            true => Some(Transaction::new_unchecked(
                &conn,
                TransactionBehavior::Immediate,
            )?),
            false => None,
        };
        if tx.is_some() {
            bodies.confirm_files();
        }
        let raw_output = bodies.output_json();
        let content = bodies.content_json();
        conn.execute(
            "INSERT INTO session_messages (
                 session_id, role, content, created_at, image_ids,
                 acp_event_kind, acp_protocol_version, acp_agent_capabilities,
                 acp_auth_methods, acp_agent_info, acp_message_id,
                 acp_tool_call_id, acp_tool_kind, acp_tool_status,
                 acp_raw_input, acp_raw_output, acp_content, acp_locations,
                 acp_usage, acp_session_info, acp_config_options,
                 acp_session_mode_state, acp_origin
             )
             VALUES (?1, ?2, '', ?3, NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
            params![
                session_id,
                role.as_str(),
                now_timestamp(),
                metadata.acp_event_kind.as_deref(),
                metadata.acp_protocol_version.as_deref(),
                agent_capabilities,
                auth_methods,
                agent_info,
                metadata.acp_message_id.as_deref(),
                metadata.acp_tool_call_id.as_deref(),
                metadata.acp_tool_kind.as_deref(),
                metadata.acp_tool_status.as_deref(),
                raw_input,
                raw_output,
                content,
                locations,
                usage,
                session_info,
                config_options,
                session_mode_state,
                metadata.acp_origin.as_deref()
            ],
        )?;
        let message_id = conn.last_insert_rowid();
        if let Some(tx) = tx {
            bodies.record_insert(&tx, message_id)?;
            tx.commit()?;
        }
        if metadata
            .acp_event_kind
            .as_deref()
            .is_some_and(|kind| TRANSCRIPT_HIDDEN_EVENT_KINDS.contains(&kind))
        {
            self.mark_metadata_row(session_id, message_id);
        }
        Ok(message_id)
    }

    /// Return the ACP metadata rows the transcript needs beyond
    /// [`Self::get_session_messages`]; see [`TRANSCRIPT_METADATA_FILTER`].
    pub fn get_session_acp_metadata_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionMessage>, StoreError> {
        let conn = self.read_conn();
        let sql = format!(
            "SELECT {SESSION_MESSAGE_COLUMNS}
             FROM session_messages
             WHERE session_id = ?1 AND {TRANSCRIPT_METADATA_FILTER}
             ORDER BY id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![session_id], transcript_message_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Every row carrying ACP metadata, unfiltered — the replay archive the
    /// writer persists. Tests use it to assert on rows the transcript
    /// projection deliberately leaves out.
    #[cfg(test)]
    pub fn get_session_acp_metadata_archive(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionMessage>, StoreError> {
        let conn = self.read_conn();
        let sql = format!(
            "SELECT {SESSION_MESSAGE_COLUMNS}
             FROM session_messages
             WHERE session_id = ?1 AND acp_event_kind IS NOT NULL
             ORDER BY id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![session_id], session_message_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Incremental variant of [`Self::get_session_acp_metadata_messages`]:
    /// returns metadata rows with `id > since_id`, plus fresh copies of
    /// `refetch_ids`. Rows for tool calls that have not reached a terminal
    /// status are updated in place by the message writer rather than
    /// re-inserted, so callers pass those ids to observe the mutations.
    /// Re-fetched rows bypass the transcript filter so a caller sees the row
    /// settle (and stops asking for it) instead of it silently vanishing.
    pub fn get_session_acp_metadata_messages_since(
        &self,
        session_id: &str,
        since_id: i64,
        refetch_ids: &[i64],
    ) -> Result<Vec<SessionMessage>, StoreError> {
        let conn = self.read_conn();
        Self::get_session_acp_metadata_messages_since_with_conn(
            &conn,
            session_id,
            since_id,
            refetch_ids,
        )
    }

    /// [`Self::get_session_acp_metadata_messages_since`] on a connection the
    /// caller already holds (see `poll_session`).
    pub(super) fn get_session_acp_metadata_messages_since_with_conn(
        conn: &Connection,
        session_id: &str,
        since_id: i64,
        refetch_ids: &[i64],
    ) -> Result<Vec<SessionMessage>, StoreError> {
        let refetch_placeholders = refetch_ids
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(", ");
        let id_filter = if refetch_ids.is_empty() {
            format!("(id > ? AND {TRANSCRIPT_METADATA_FILTER})")
        } else {
            format!("((id > ? AND {TRANSCRIPT_METADATA_FILTER}) OR id IN ({refetch_placeholders}))")
        };
        let sql = format!(
            "SELECT {SESSION_MESSAGE_COLUMNS}
             FROM session_messages
             WHERE session_id = ? AND acp_event_kind IS NOT NULL AND {id_filter}
             ORDER BY id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut query_params: Vec<&dyn rusqlite::ToSql> = vec![&session_id, &since_id];
        for id in refetch_ids {
            query_params.push(id);
        }
        let rows = stmt.query_map(&query_params[..], transcript_message_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Return the latest ACP initialization metadata row for a session.
    ///
    /// This exposes negotiated provider/protocol/capability data without
    /// including metadata-only rows in the legacy transcript projection.
    pub fn get_session_acp_initialization(
        &self,
        session_id: &str,
    ) -> Result<Option<AcpMessageMetadata>, StoreError> {
        let conn = self.read_conn();
        let sql = format!(
            "SELECT {SESSION_MESSAGE_COLUMNS}
             FROM session_messages
             WHERE session_id = ?1 AND acp_event_kind = 'initialize'
             ORDER BY id DESC
             LIMIT 1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params![session_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(session_message_from_row(row)?.acp)),
            None => Ok(None),
        }
    }

    /// The user message that opened a session's latest run — the prompt
    /// `start_session` wrote, which its `turn_start_message_id` names.
    ///
    /// A run's prompt is written before its connection exists, so the next
    /// row the run writes is the connection's `initialize` — or nothing yet,
    /// while it is still connecting. A steer delivered mid-turn is a later
    /// user row too, as is a follow-up a held connection serves, but the
    /// turn's output follows those instead, so they don't count. A steer
    /// nothing has followed yet looks like a prompt whose connection never
    /// started, and is taken for one: the turn then reads as never having
    /// reached the agent (see [`Self::agent_answered_message`]), which errs
    /// away from a false completion.
    ///
    /// Hidden rows tagged with an `acp_origin` are passed over, but that does
    /// not set an earlier turn's background output apart: its text and tool
    /// rows are plain ones, and only the hidden `agent_message_chunk` row
    /// written beside its text carries the origin. A row of it between a
    /// run's prompt and that run's `initialize` would hide the prompt. None
    /// lands there for a remote session, the only kind this is asked about:
    /// a new run starts once the previous connection has settled, and no
    /// frame for the session reaches the new connection before it loads it.
    pub fn get_turn_prompt_message(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionMessage>, StoreError> {
        let conn = self.read_conn();
        let sql = format!(
            "SELECT {SESSION_MESSAGE_COLUMNS}
             FROM session_messages AS prompt
             WHERE session_id = ?1 AND role = 'user' AND acp_event_kind IS NULL
               AND COALESCE(
                 (SELECT COALESCE(next.acp_event_kind, '') = 'initialize'
                  FROM session_messages AS next
                  WHERE next.session_id = ?1 AND next.id > prompt.id
                    AND next.acp_origin IS NULL
                  ORDER BY next.id
                  LIMIT 1),
                 1)
             ORDER BY id DESC
             LIMIT 1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params![session_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(session_message_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// The `initialize` row of the connection that served the run message
    /// `prompt_id` opened (see [`Self::get_turn_prompt_message`]): the first
    /// one after it. Any agent process that connection ran on was up by the
    /// time it was written. A later connection to the same turn, such as a
    /// reattachment, writes its own after the turn's output.
    pub fn get_turn_initialize_message(
        &self,
        session_id: &str,
        prompt_id: i64,
    ) -> Result<Option<SessionMessage>, StoreError> {
        let conn = self.read_conn();
        let sql = format!(
            "SELECT {SESSION_MESSAGE_COLUMNS}
             FROM session_messages
             WHERE session_id = ?1 AND id > ?2 AND acp_event_kind = 'initialize'
             ORDER BY id
             LIMIT 1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params![session_id, prompt_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(session_message_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// The hidden rows that show where a session's turns start and end, in
    /// id order: each connection's `initialize`, and the `prompt_response` or
    /// `prompt_error` that answered a `session/prompt`.
    ///
    /// A user row alone does not say whether it started a turn or was
    /// steered into one in flight; these rows do, read beside the visible
    /// transcript ([`Self::get_session_messages`], which leaves them out).
    /// A `prompt_response` is written only when the agent reported usage
    /// with it, and a turn that died with its process has neither end row.
    pub fn get_session_turn_boundary_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionMessage>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT {SESSION_MESSAGE_COLUMNS}
             FROM session_messages
             WHERE session_id = ?1
               AND acp_event_kind IN ('initialize', 'prompt_response', 'prompt_error')
             ORDER BY id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![session_id], session_message_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Whether the agent has answered message `message_id` of a session: a
    /// row of its own output for the turn — text, a tool call or its result,
    /// a plan, the turn's response — follows it. The rows a connection writes
    /// before it sends the prompt (`initialize`, mode, config and command
    /// updates) don't count. Nor do hidden rows tagged with an `acp_origin`,
    /// but an earlier turn's background output would: its text and tool rows
    /// are plain ones. None follows a remote run's prompt (see
    /// [`Self::get_turn_prompt_message`]).
    pub fn agent_answered_message(
        &self,
        session_id: &str,
        message_id: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.read_conn();
        conn.query_row(
            &format!(
                "SELECT EXISTS(
                   SELECT 1 FROM session_messages
                   WHERE session_id = ?1 AND id > ?2 AND {AGENT_OUTPUT_FILTER})"
            ),
            params![session_id, message_id],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Whether the session's transcript holds a user message whose text is
    /// exactly `content`.
    ///
    /// A prompt Staged sends on its own is stored as a plain user row, so
    /// this is how a caller asks whether a session was ever sent one (see
    /// `session_runner::auth_resume`).
    pub fn session_has_user_message(
        &self,
        session_id: &str,
        content: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.read_conn();
        conn.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM session_messages
               WHERE session_id = ?1 AND role = 'user' AND content = ?2)",
            params![session_id, content],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Whether a session's agent reached its model provider at or after
    /// `since`: the session recorded a tool call or its result, a result the
    /// agent did not mark as an error, or a prompt response.
    ///
    /// Backs the network gate's probe check, which knows when it claimed the
    /// probe but not which row its prompt will be. It is narrower than
    /// [`Self::agent_answered_message`] on purpose. A turn that fails because
    /// the provider is unreachable still records agent output: Claude prints
    /// the failure as a message chunk ("API Error: Can't reach the API
    /// server"), then a `response_result` with `is_error: true`, and the
    /// writer stores that text as a plain assistant row. None of those shows
    /// that a request got through, so message text and plans never count
    /// here and a result counts only without the error mark.
    pub fn session_reached_provider_since(
        &self,
        session_id: &str,
        since: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.read_conn();
        conn.query_row(
            &format!(
                "SELECT EXISTS(
                   SELECT 1 FROM session_messages
                   WHERE session_id = ?1 AND created_at >= ?2 AND acp_origin IS NULL
                     AND (role = 'tool_result' OR {PROVIDER_ANSWER_ROWS}))"
            ),
            params![session_id, since],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// The first of `session_ids`, in the order given, whose agent was
    /// answered by its model provider at or after `since`: the session
    /// recorded a tool call, a result the agent did not mark as an error, or
    /// a prompt response. `None` when none was. One reader for the whole
    /// list.
    ///
    /// Narrower than [`Self::session_reached_provider_since`] by the tool
    /// result. A tool's result is recorded when the tool finishes on this
    /// machine, and says nothing about what the provider will make of the
    /// request that carries it back: a session that was in the middle of a
    /// long command when the agent's credential stopped working records one
    /// before it finds out. The caller here asks whether the credential
    /// worked after a moment (`session_runner::auth_resume`), so only a row
    /// the provider's own answer produced counts.
    pub fn first_session_answered_by_provider_since(
        &self,
        session_ids: &[String],
        since: i64,
    ) -> Result<Option<String>, StoreError> {
        if session_ids.is_empty() {
            return Ok(None);
        }
        let conn = self.read_conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT EXISTS(
               SELECT 1 FROM session_messages
               WHERE session_id = ?1 AND created_at >= ?2 AND acp_origin IS NULL
                 AND ({PROVIDER_ANSWER_ROWS}))"
        ))?;
        for session_id in session_ids {
            if stmt.query_row(params![session_id, since], |row| row.get(0))? {
                return Ok(Some(session_id.clone()));
            }
        }
        Ok(None)
    }

    /// Count assistant messages created after a given timestamp.
    pub fn count_assistant_messages_after(
        &self,
        session_id: &str,
        after_timestamp: i64,
    ) -> Result<i64, StoreError> {
        let conn = self.read_conn();
        let count: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM session_messages
                 WHERE session_id = ?1 AND created_at > ?2 AND {VISIBLE_ASSISTANT_FILTER}"
            ),
            params![session_id, after_timestamp],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// When a session's chat last got a reply it shows, and when the user last
    /// read it (`sessions.chat_read_at`): the inputs to a note row's chat
    /// button. Either is `None` when there is no such reply, or no read yet.
    ///
    /// The reply time is the newest reply's `created_at`, newest by id (see
    /// [`session_chat_activity_sql`]).
    pub fn session_chat_activity(
        &self,
        session_id: &str,
    ) -> Result<(Option<i64>, Option<i64>), StoreError> {
        let conn = self.read_conn();
        conn.query_row(&session_chat_activity_sql(), params![session_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(Into::into)
    }

    /// The id of the session's newest user message: where its latest turn
    /// starts. `None` for a session with no user message.
    ///
    /// The runner gets this from the prompt it persists; a turn finished by
    /// someone else (the reconcile service, after the runner is gone) reads
    /// it back to scope note extraction to that turn.
    pub fn latest_user_message_id(&self, session_id: &str) -> Result<Option<i64>, StoreError> {
        let conn = self.read_conn();
        let id = conn.query_row(
            "SELECT MAX(id) FROM session_messages WHERE session_id = ?1 AND role = 'user'",
            params![session_id],
            |row| row.get::<_, Option<i64>>(0),
        )?;
        Ok(id)
    }

    /// Get messages with id >= since_id, plus fresh copies of `refetch_ids`.
    ///
    /// The inclusive `>=` re-fetches the last known message so the caller
    /// picks up streaming content updates to the tail. `refetch_ids` covers an
    /// assistant row the message writer is still extending behind later
    /// tool-call rows (a mid-message tool call interrupts but does not close
    /// it), which the tail re-fetch can no longer reach.
    pub fn get_session_messages_since(
        &self,
        session_id: &str,
        since_id: i64,
        refetch_ids: &[i64],
    ) -> Result<Vec<SessionMessage>, StoreError> {
        let conn = self.read_conn();
        Self::get_session_messages_since_with_conn(&conn, session_id, since_id, refetch_ids)
    }

    /// [`Self::get_session_messages_since`] on a connection the caller already
    /// holds (see `poll_session`).
    pub(super) fn get_session_messages_since_with_conn(
        conn: &Connection,
        session_id: &str,
        since_id: i64,
        refetch_ids: &[i64],
    ) -> Result<Vec<SessionMessage>, StoreError> {
        let refetch_placeholders = refetch_ids
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(", ");
        let id_filter = if refetch_ids.is_empty() {
            "id >= ?".to_string()
        } else {
            format!("(id >= ? OR id IN ({refetch_placeholders}))")
        };
        let sql = format!(
            "SELECT {SESSION_MESSAGE_COLUMNS}
             FROM session_messages
             WHERE session_id = ?
               AND {id_filter}
               AND {VISIBLE_MESSAGE_FILTER}
             ORDER BY id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut query_params: Vec<&dyn rusqlite::ToSql> = vec![&session_id, &since_id];
        for id in refetch_ids {
            query_params.push(id);
        }
        let rows = stmt.query_map(&query_params[..], transcript_message_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}
