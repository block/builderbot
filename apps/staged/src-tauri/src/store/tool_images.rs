//! Read-side projection of base64 tool-result images.
//!
//! Agents return screenshots and `read` results for image files as base64
//! blocks inside `acp_raw_output` (Claude's `{"type":"image","source":
//! {"type":"base64","data":…}}`) and again inside `acp_content` (ACP's
//! `{"type":"content","content":{"type":"image","data":…,"mimeType":…}}`).
//! A session with a couple of dozen screenshots carries ~12 MB of base64 that
//! the client only ever looks at once a tool card is expanded. The transcript
//! queries therefore replace each block's payload with a reference:
//!
//! ```json
//! {"type":"image","ref":"<message_id>/<output|content>/<index>","mimeType":"image/png"}
//! ```
//!
//! and the bytes are fetched on demand through [`Store::get_tool_image`]
//! (`GET /api/tool-images/{ref}` on the web, the `get_tool_image` command
//! under Tauri).
//!
//! Where the bytes are depends on when the row settled. A row that settled
//! under migration 0053 or later has them in a file: the column holds
//! `{"type":"image","ref":"sha256:<hex>","mimeType":…}` and the `tool_images`
//! table maps the block to the file (see `tool_image_settle.rs`). An older
//! row still has the base64 in the column until the background walk in
//! `tool_image_backfill.rs` moves it. The projection gives both the
//! same positional reference, and [`Store::get_tool_image`] resolves it
//! through the table first and falls back to the column. The replay, archive
//! and initialization readers see the column as it is stored, and none of
//! them reads an image out of it.
//!
//! Only rows whose `acp_tool_status` is terminal are projected, the same gate
//! `tool_bodies.rs` applies. A ref's identity is positional
//! (`<message_id>/<field>/<index>`) and the route serves it with a year-long
//! `immutable` cache lifetime, which is only honest once the block list can
//! no longer change: an in-flight `tool_call_update` that already carries an
//! image could be replaced or reordered by a later update before the row
//! settles. In-flight rows therefore ship their base64 inline (the client's
//! inline branch renders them as before), and [`Store::get_tool_image`]
//! refuses to resolve a ref into an unsettled row so a stale ref cannot pin
//! the wrong bytes in a browser cache.

use std::fmt;

use rusqlite::{params, OptionalExtension};
use serde_json::{Map, Value};

use super::models::SessionMessage;
use super::tool_bodies::is_settled_tool_status;
use super::{Store, StoreError};

/// What the `ref` of a block whose bytes are in a file starts with; the
/// file's hash follows. A projected reference starts with a message id, so
/// the two cannot be confused.
const STORED_REF_PREFIX: &str = "sha256:";

/// Which column of the row a reference points into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolImageField {
    /// `acp_raw_output`
    Output,
    /// `acp_content`
    Content,
}

impl ToolImageField {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "output" => Some(Self::Output),
            "content" => Some(Self::Content),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Output => "output",
            Self::Content => "content",
        }
    }

    pub(super) fn column(self) -> &'static str {
        match self {
            Self::Output => "acp_raw_output",
            Self::Content => "acp_content",
        }
    }
}

impl fmt::Display for ToolImageField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A decoded tool-result image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolImage {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// Rewrite every base64 image block in a settled tool row's ACP output and
/// content into reference form; in-flight rows are left as they are. Used by
/// the transcript queries only.
pub(super) fn project_tool_images(message: &mut SessionMessage) {
    if !is_settled_tool_status(message.acp.acp_tool_status.as_deref()) {
        return;
    }
    let id = message.id;
    if let Some(output) = message.acp.acp_raw_output.as_mut() {
        project_blocks(output, id, ToolImageField::Output);
    }
    if let Some(content) = message.acp.acp_content.as_mut() {
        project_blocks(content, id, ToolImageField::Content);
    }
}

pub(super) fn project_blocks(value: &mut Value, message_id: i64, field: ToolImageField) {
    let Some(blocks) = blocks_mut(value) else {
        return;
    };
    for (index, entry) in blocks.iter_mut().enumerate() {
        let Some(block) = image_block_mut(entry) else {
            continue;
        };
        let Some(mime_type) = base64_image(block)
            .map(|(mime_type, _)| mime_type)
            .or_else(|| stored_image(block).map(|(mime_type, _)| mime_type))
        else {
            continue;
        };
        let reference = format!("{message_id}/{field}/{index}");
        *block = reference_block(block, reference, mime_type);
    }
}

/// `block` with its payload replaced by `reference`: every other key is
/// kept, so annotations and the like survive.
fn reference_block(block: &Value, reference: String, mime_type: String) -> Value {
    let mut projected = Map::new();
    if let Some(object) = block.as_object() {
        for (key, value) in object {
            // `source` only ever holds the payload and its media type.
            if !matches!(
                key.as_str(),
                "source" | "data" | "mimeType" | "media_type" | "ref"
            ) {
                projected.insert(key.clone(), value.clone());
            }
        }
    }
    projected.insert("type".into(), Value::String("image".into()));
    projected.insert("ref".into(), Value::String(reference));
    projected.insert("mimeType".into(), Value::String(mime_type));
    Value::Object(projected)
}

/// The block stored in place of a base64 image block once its bytes are in
/// the file named `hash`.
pub(super) fn stored_block(block: &Value, hash: &str, mime_type: String) -> Value {
    reference_block(block, format!("{STORED_REF_PREFIX}{hash}"), mime_type)
}

/// `(mime type, hash)` of an image block whose bytes are in a file.
pub(super) fn stored_image(block: &Value) -> Option<(String, &str)> {
    let hash = block
        .get("ref")?
        .as_str()?
        .strip_prefix(STORED_REF_PREFIX)?;
    let mime_type = block.get("mimeType")?.as_str()?;
    (super::tool_image_files::is_hash(hash) && is_image_mime_type(mime_type))
        .then(|| (mime_type.to_string(), hash))
}

/// The block list a tool result carries: either the value itself (ACP and
/// Claude) or its `content` array (MCP results).
pub(super) fn blocks_mut(value: &mut Value) -> Option<&mut Vec<Value>> {
    match value {
        Value::Array(blocks) => Some(blocks),
        Value::Object(object) => object.get_mut("content").and_then(Value::as_array_mut),
        _ => None,
    }
}

pub(super) fn blocks(value: &Value) -> Option<&Vec<Value>> {
    match value {
        Value::Array(blocks) => Some(blocks),
        Value::Object(object) => object.get("content").and_then(Value::as_array),
        _ => None,
    }
}

/// Unwrap ACP's `{"type":"content","content":{…}}` envelope, then accept the
/// entry only if it is an image block.
pub(super) fn image_block_mut(entry: &mut Value) -> Option<&mut Value> {
    let block = if entry.get("type").and_then(Value::as_str) == Some("content")
        && entry.get("content").is_some_and(Value::is_object)
    {
        entry.get_mut("content")?
    } else {
        entry
    };
    (block.get("type").and_then(Value::as_str) == Some("image")).then_some(block)
}

pub(super) fn image_block(entry: &Value) -> Option<&Value> {
    let block = if entry.get("type").and_then(Value::as_str) == Some("content")
        && entry.get("content").is_some_and(Value::is_object)
    {
        entry.get("content")?
    } else {
        entry
    };
    (block.get("type").and_then(Value::as_str) == Some("image")).then_some(block)
}

/// `(mime type, base64 payload)` of an image block that embeds its data.
/// ACP/MCP put `data`/`mimeType` on the block; Claude nests them in `source`
/// with `media_type`. Mirrors `toolCallImageContent` in `toolCallImages.ts`,
/// so the server projects exactly the blocks the client would have rendered
/// inline.
pub(super) fn base64_image(block: &Value) -> Option<(String, &str)> {
    let source = match block.get("source") {
        Some(source) if source.is_object() => source,
        _ => block,
    };
    let data = source.get("data")?.as_str()?;
    if data.is_empty() {
        return None;
    }
    let mime_type = source
        .get("mimeType")
        .or_else(|| source.get("media_type"))?
        .as_str()?;
    is_image_mime_type(mime_type).then(|| (mime_type.to_string(), data))
}

/// The client's `/^image\/[a-z0-9.+-]+$/i`; also what the route is willing
/// to put in a `Content-Type` header.
pub fn is_image_mime_type(value: &str) -> bool {
    let Some(subtype) = value
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("image/"))
        .and(value.get(6..))
    else {
        return false;
    };
    !subtype.is_empty()
        && subtype
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
}

impl Store {
    /// The image a transcript reference points at. `None` when the row,
    /// field or index does not resolve to an image block, or when the row
    /// has not settled: the transcript never emits a ref for an in-flight
    /// row, and serving one would let the route's `immutable` response cache
    /// bytes the row may still replace.
    ///
    /// A block the `tool_images` table knows is read from its file, with no
    /// read of the row's bodies. Any other is a row from before the table,
    /// and is decoded from the base64 in its column.
    pub fn get_tool_image(
        &self,
        message_id: i64,
        field: ToolImageField,
        index: usize,
    ) -> Result<Option<ToolImage>, StoreError> {
        // status, then the file's hash and MIME type, or else the column
        type Found = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let found: Option<Found> = {
            let conn = self.read_conn();
            let sql = format!(
                "SELECT m.acp_tool_status, t.hash, t.mime_type,
                        CASE WHEN t.hash IS NULL THEN m.{} END
                 FROM session_messages m
                 LEFT JOIN tool_images t
                   ON t.message_id = m.id AND t.field = ?2 AND t.block_index = ?3
                 WHERE m.id = ?1",
                field.column()
            );
            conn.query_row(
                &sql,
                params![message_id, field.as_str(), index as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
        };
        let Some((status, hash, mime_type, raw)) = found else {
            return Ok(None);
        };
        if !is_settled_tool_status(status.as_deref()) {
            return Ok(None);
        }
        if let (Some(hash), Some(mime_type)) = (hash, mime_type) {
            let Some(dir) = self.tool_image_dir.as_ref() else {
                return Err(StoreError(format!(
                    "Tool image {message_id}/{field}/{index} is in a file, and this store has \
                     no directory for them"
                )));
            };
            let bytes = dir.read(&hash).map_err(|e| {
                StoreError(format!(
                    "Couldn't read the file of tool image {message_id}/{field}/{index} \
                     ({hash}): {e}"
                ))
            })?;
            return Ok(Some(ToolImage { mime_type, bytes }));
        }
        let Some(value) = raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()) else {
            return Ok(None);
        };
        let Some((mime_type, data)) = blocks(&value)
            .and_then(|blocks| blocks.get(index))
            .and_then(image_block)
            .and_then(base64_image)
        else {
            return Ok(None);
        };
        Ok(Some(ToolImage {
            mime_type,
            bytes: decode_base64(data).map_err(|e| {
                StoreError(format!("Invalid base64 image in message {message_id}: {e}"))
            })?,
        }))
    }
}

/// The bytes of a block's base64 payload, as [`Store::get_tool_image`] has
/// always decoded one. A file holds exactly these bytes.
pub(super) fn decode_base64(data: &str) -> Result<Vec<u8>, base64::DecodeError> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(data.trim())
}
