//! Moving a tool row's images out of `session_messages` when it settles.
//!
//! An in-flight tool row keeps its images as the agent sent them, base64 in
//! `acp_raw_output` and `acp_content`: the writer may still replace the block
//! list, and the transcript ships such a row whole (see `tool_images.rs`).
//! Once the row's status is terminal the block list is final, and the write
//! that makes it so moves each image to a file (see `tool_image_files.rs`),
//! leaves `{"type":"image","ref":"sha256:<hex>","mimeType":…}` in its place,
//! and records the block in the `tool_images` table (migration 0053).
//!
//! Writes do this only to the row they are writing. A row that settled
//! before migration 0053 keeps its base64, which every reader still takes,
//! until the walk in `tool_image_backfill.rs` reaches it and leaves it as
//! the settling write would have.
//!
//! # Files and rows
//!
//! A file is written before the row that names it, and removed only after
//! the last row that names it is gone, so a crash leaves at worst a file no
//! row names. [`Store::remove_unreferenced_tool_images`] removes those.
//!
//! The file is written without the write connection where the write can
//! tell beforehand that the row will be settled, which is the usual case:
//! the update that carries the result carries the terminal status. That
//! leaves a window in which a sweep could remove a file whose row is not
//! written yet, or a file that was already there and is about to be shared.
//! Both sides close it inside a `BEGIN IMMEDIATE` transaction, which one
//! connection holds at a time, in this process or another on the same
//! database. The write checks its files again there, and puts back any that
//! went. The sweep asks there whether a row names the file, and removes it
//! only if none does.
//!
//! If a file cannot be written the image stays in the column as base64, as
//! it would have before, and the row reads through the fallback.

use std::collections::HashSet;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;

use super::models::AcpMessageMetadata;
use super::tool_image_files::{hash_of, ToolImageDir};
use super::tool_images::{
    base64_image, blocks, blocks_mut, decode_base64, image_block, image_block_mut, stored_block,
    ToolImageField,
};
use super::{Store, StoreError};

/// How many files a sweep checks and removes in one hold of the write
/// connection.
const SWEEP_BATCH: usize = 64;

/// One image moved to a file, and the block that now stands for it.
struct MovedImage {
    index: usize,
    hash: String,
    mime_type: String,
    /// Kept until the row is written, in case the file has to be put back.
    bytes: Vec<u8>,
}

/// One of the two bodies of a tool row that can hold images, as a write is
/// about to store it.
struct Body<'a> {
    field: ToolImageField,
    /// The body the write was given. `None` leaves the column as it is.
    supplied: Option<&'a Value>,
    /// The body with its images moved to files, when any were: what the
    /// write stores in place of `supplied`, or of the column's own value.
    rewritten: Option<Value>,
    images: Vec<MovedImage>,
}

impl<'a> Body<'a> {
    fn new(field: ToolImageField, supplied: Option<&'a Value>) -> Self {
        Self {
            field,
            supplied,
            rewritten: None,
            images: Vec::new(),
        }
    }

    /// The value the write stores in the column, if it stores one.
    fn written(&self) -> Option<&Value> {
        self.rewritten.as_ref().or(self.supplied)
    }

    fn move_supplied(&mut self, dir: &ToolImageDir) {
        if self.rewritten.is_some() {
            return;
        }
        if let Some(value) = self.supplied.filter(|value| has_inline_images(value)) {
            self.move_images(value.clone(), dir);
        }
    }

    /// Move the images of the body the row already holds, for a write that
    /// settles the row without supplying this body again.
    fn move_stored(
        &mut self,
        conn: &Connection,
        message_id: i64,
        dir: &ToolImageDir,
    ) -> Result<(), StoreError> {
        if self.supplied.is_some() {
            return Ok(());
        }
        // The column is read only if it can hold an inline image. Both
        // strings are in every such block as `serde_json` writes it.
        let column = self.field.column();
        let stored: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT CASE WHEN instr({column}, '\"image\"') > 0
                                  AND instr({column}, '\"data\"') > 0
                                 THEN {column} END
                     FROM session_messages WHERE id = ?1"
                ),
                params![message_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(value) = stored.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
            self.move_images(value, dir);
        }
        Ok(())
    }

    fn move_images(&mut self, mut value: Value, dir: &ToolImageDir) {
        let images = move_images_to_files(&mut value, dir);
        if !images.is_empty() {
            self.rewritten = Some(value);
            self.images = images;
        }
    }

    /// Move the images of `stored`, the column's text as a read found it,
    /// for a row that settled before its images went to files. Whether
    /// every image that could be moved was: `false` means a file could not
    /// be written.
    fn move_stored_text(&mut self, stored: &str, dir: &ToolImageDir) -> bool {
        let Ok(mut value) = serde_json::from_str::<Value>(stored) else {
            return true;
        };
        let images = move_images_to_files(&mut value, dir);
        let all_moved = !has_movable_images(&value);
        if !images.is_empty() {
            self.rewritten = Some(value);
            self.images = images;
        }
        all_moved
    }

    /// Check, with the write transaction open, that every file is still
    /// there, and put back any that is not. If one cannot be put back the
    /// body goes in as it was, base64 and all.
    fn confirm_files(&mut self, dir: &ToolImageDir) {
        for image in &self.images {
            if let Err(e) = dir.ensure(&image.hash, &image.bytes) {
                log::warn!(
                    "Couldn't keep tool image file {}; its row keeps the image inline: {e}",
                    image.hash
                );
                self.rewritten = None;
                self.images.clear();
                return;
            }
        }
    }

    fn record(&self, conn: &Connection, message_id: i64, replace: bool) -> Result<(), StoreError> {
        if replace && self.written().is_some() {
            // The column is being overwritten, so whatever its old blocks
            // were no longer applies.
            conn.execute(
                "DELETE FROM tool_images WHERE message_id = ?1 AND field = ?2",
                params![message_id, self.field.as_str()],
            )?;
        }
        for image in &self.images {
            conn.execute(
                "INSERT INTO tool_images
                     (message_id, field, block_index, hash, mime_type, size_bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    message_id,
                    self.field.as_str(),
                    image.index as i64,
                    image.hash,
                    image.mime_type,
                    image.bytes.len() as i64
                ],
            )?;
        }
        Ok(())
    }
}

/// The `acp_raw_output` and `acp_content` of one write to a tool row, and
/// the images moved out of them.
pub(super) struct SettlingBodies<'a> {
    dir: Option<&'a ToolImageDir>,
    output: Body<'a>,
    content: Body<'a>,
}

impl<'a> SettlingBodies<'a> {
    pub(super) fn new(dir: Option<&'a ToolImageDir>, metadata: &'a AcpMessageMetadata) -> Self {
        Self {
            dir,
            output: Body::new(ToolImageField::Output, metadata.acp_raw_output.as_ref()),
            content: Body::new(ToolImageField::Content, metadata.acp_content.as_ref()),
        }
    }

    /// The bodies a settled row already holds, as a read found their
    /// columns, with their images moved to files: what
    /// [`Self::move_stored`] makes of a row at the write that settles it,
    /// for a row that settled before there were files (see
    /// `tool_image_backfill.rs`). `None` for a column the read did not
    /// bring. The files are written here, so call it with no connection
    /// held.
    ///
    /// With the bodies comes whether every image that could be moved was.
    /// `false` means a file could not be written, and the row should be
    /// left for another time.
    pub(super) fn of_stored(
        dir: &'a ToolImageDir,
        output: Option<&str>,
        content: Option<&str>,
    ) -> (Self, bool) {
        let mut bodies = Self {
            dir: Some(dir),
            output: Body::new(ToolImageField::Output, None),
            content: Body::new(ToolImageField::Content, None),
        };
        let output_moved = output.map_or(true, |text| bodies.output.move_stored_text(text, dir));
        let content_moved = content.map_or(true, |text| bodies.content.move_stored_text(text, dir));
        (bodies, output_moved && content_moved)
    }

    /// How many images were moved, and how many bytes they are as files
    /// (a file two blocks share is counted for each).
    pub(super) fn moved(&self) -> (usize, u64) {
        let images = self.output.images.iter().chain(&self.content.images);
        images.fold((0, 0), |(count, bytes), image| {
            (count + 1, bytes + image.bytes.len() as u64)
        })
    }

    /// Move the images of the supplied bodies to files. For a write whose
    /// row is, or is about to be, settled. Safe to call again: a body is
    /// moved once.
    pub(super) fn move_supplied(&mut self) {
        if let Some(dir) = self.dir {
            self.output.move_supplied(dir);
            self.content.move_supplied(dir);
        }
    }

    /// Move the images of the bodies the row already holds and this write
    /// does not supply. For the write that settles a row whose result came
    /// in an earlier update.
    pub(super) fn move_stored(
        &mut self,
        conn: &Connection,
        message_id: i64,
    ) -> Result<(), StoreError> {
        if let Some(dir) = self.dir {
            self.output.move_stored(conn, message_id, dir)?;
            self.content.move_stored(conn, message_id, dir)?;
        }
        Ok(())
    }

    /// See [`Body::confirm_files`]. Call with the write transaction open.
    pub(super) fn confirm_files(&mut self) {
        if let Some(dir) = self.dir {
            self.output.confirm_files(dir);
            self.content.confirm_files(dir);
        }
    }

    pub(super) fn has_images(&self) -> bool {
        !(self.output.images.is_empty() && self.content.images.is_empty())
    }

    /// The JSON to store in `acp_raw_output`; `None` leaves the column.
    pub(super) fn output_json(&self) -> Option<String> {
        json(self.output.written())
    }

    /// The JSON to store in `acp_content`; `None` leaves the column.
    pub(super) fn content_json(&self) -> Option<String> {
        json(self.content.written())
    }

    /// Record the moved images of a row this write has just updated. The
    /// rows of each body it overwrote are replaced, images or not.
    pub(super) fn record_update(
        &self,
        conn: &Connection,
        message_id: i64,
    ) -> Result<(), StoreError> {
        self.output.record(conn, message_id, true)?;
        self.content.record(conn, message_id, true)
    }

    /// Record the moved images of a row this write has just inserted.
    pub(super) fn record_insert(
        &self,
        conn: &Connection,
        message_id: i64,
    ) -> Result<(), StoreError> {
        self.output.record(conn, message_id, false)?;
        self.content.record(conn, message_id, false)
    }
}

fn json(value: Option<&Value>) -> Option<String> {
    value.and_then(|v| serde_json::to_string(v).ok())
}

fn has_inline_images(value: &Value) -> bool {
    blocks(value).is_some_and(|blocks| {
        blocks
            .iter()
            .any(|entry| image_block(entry).and_then(base64_image).is_some())
    })
}

/// Whether `value` still holds an image [`move_images_to_files`] would
/// move: after that has run, one whose file could not be written.
fn has_movable_images(value: &Value) -> bool {
    blocks(value).is_some_and(|blocks| {
        blocks.iter().any(|entry| {
            image_block(entry)
                .and_then(base64_image)
                .is_some_and(|(_, data)| decode_base64(data).is_ok())
        })
    })
}

/// Write every base64 image block of `value` to its file and replace the
/// block with the stored form. The blocks are the ones the read projection
/// in `tool_images.rs` turns into references, at the same indexes. A block
/// whose payload does not decode, or whose file cannot be written, is left
/// as it is.
fn move_images_to_files(value: &mut Value, dir: &ToolImageDir) -> Vec<MovedImage> {
    let mut moved = Vec::new();
    let Some(blocks) = blocks_mut(value) else {
        return moved;
    };
    for (index, entry) in blocks.iter_mut().enumerate() {
        let Some(block) = image_block_mut(entry) else {
            continue;
        };
        let Some((mime_type, data)) = base64_image(block) else {
            continue;
        };
        let Ok(bytes) = decode_base64(data) else {
            continue;
        };
        let hash = hash_of(&bytes);
        if let Err(e) = dir.ensure(&hash, &bytes) {
            log::warn!("Couldn't write tool image file {hash}; the image stays inline: {e}");
            continue;
        }
        *block = stored_block(block, &hash, mime_type.clone());
        moved.push(MovedImage {
            index,
            hash,
            mime_type,
            bytes,
        });
    }
    moved
}

impl Store {
    /// How many blocks the `tool_images` table holds. A delete compares this
    /// before and after to learn whether it took any with it, through
    /// whichever cascade.
    pub(super) fn tool_image_rows(conn: &Connection) -> Option<i64> {
        conn.query_row("SELECT COUNT(*) FROM tool_images", [], |row| row.get(0))
            .ok()
    }

    /// [`Self::remove_unreferenced_tool_images`] for a delete that took
    /// `tool_images` rows with it. The delete has landed, so a failure here
    /// is logged and the files wait for the next sweep. Call it without the
    /// write connection held.
    pub(super) fn remove_tool_images_after_delete(&self) {
        if let Err(e) = self.remove_unreferenced_tool_images() {
            log::warn!("Couldn't remove the tool image files a delete left unused: {e}");
        }
    }

    /// Remove the tool image files no `tool_images` row names: those of
    /// deleted sessions, and any a crash left between writing a file and
    /// writing its row. Returns how many were removed.
    ///
    /// The directory is listed and the named hashes read without the write
    /// connection. Each file that looks unused is then checked again and
    /// removed inside a `BEGIN IMMEDIATE` transaction, a batch at a time
    /// (see the module docs for why that is enough).
    pub fn remove_unreferenced_tool_images(&self) -> Result<usize, StoreError> {
        let Some(dir) = self.tool_image_dir.as_ref() else {
            return Ok(0);
        };
        let on_disk = dir.hashes();
        if on_disk.is_empty() {
            return Ok(0);
        }
        let named: HashSet<String> = {
            let conn = self.read_conn();
            let mut statement = conn.prepare("SELECT DISTINCT hash FROM tool_images")?;
            let hashes = statement.query_map([], |row| row.get(0))?;
            hashes.collect::<Result<_, _>>()?
        };
        let unused: Vec<String> = on_disk
            .into_iter()
            .filter(|hash| !named.contains(hash))
            .collect();
        let mut removed = 0;
        for batch in unused.chunks(SWEEP_BATCH) {
            let mut conn = self.conn.lock().unwrap();
            // Nothing is written; the transaction is the lock.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut is_named =
                tx.prepare("SELECT EXISTS(SELECT 1 FROM tool_images WHERE hash = ?1)")?;
            for hash in batch {
                if is_named.query_row(params![hash], |row| row.get::<_, bool>(0))? {
                    continue;
                }
                match dir.remove(hash) {
                    Ok(()) => removed += 1,
                    Err(e) => log::warn!("Couldn't remove unused tool image file {hash}: {e}"),
                }
            }
        }
        Ok(removed)
    }
}
