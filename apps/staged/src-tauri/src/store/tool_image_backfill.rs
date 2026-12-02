//! Moving the images of rows that settled before migration 0053 to files.
//!
//! A tool row that settles now has its images moved out of
//! `session_messages` by the write that settles it (`tool_image_settle.rs`).
//! Rows that settled under an earlier build still hold theirs as base64, and
//! on a long-used store those are most of the database. This walks them once,
//! in the background after launch, and leaves each as the settling write
//! would have: the same block in the column, the same `tool_images` rows,
//! the same file. Nothing a reader returns changes, so nothing is told about
//! it but the log.
//!
//! # The walk
//!
//! It goes through `session_messages` by ascending id, a step at a time:
//!
//! 1. **Read.** One hold of a reader walks up to [`Pacing::scan_rows`] rows
//!    after the cursor and takes the bodies of the settled ones that can
//!    hold an inline image, stopping early once it has
//!    [`Pacing::batch_bytes`] of them.
//! 2. **Move.** With no connection held, each body's images are decoded and
//!    written to their files, synced.
//! 3. **Write.** One short transaction on the write connection swaps each
//!    row's bodies for the rewritten ones, records the blocks in
//!    `tool_images`, and moves the cursor to the last row the step walked.
//!
//! The cursor is `app_metadata.tool_image_backfill_cursor` (migration 0054).
//! It moves in the transaction that writes a step's rows, so a quit or a
//! crash at any point loses at most the step in hand: its files are there
//! and nothing names them, and the next launch does the step again and
//! finds them. When the walk reaches the newest message it had at its start
//! it is done. Later rows settle through the write path, and the next
//! launch walks only those.
//!
//! # Staying out of the way
//!
//! - The reads are in the background lane ([`super::background_reads`]), so
//!   they leave readers for the UI.
//! - Before each step, and again before its write, the walk waits until no
//!   queued write is waiting or running and none has been for
//!   [`Pacing::quiet`]. Every write of a session whose agent is answering
//!   goes through that queue, so this is also "no session is streaming".
//!   A machine that is never quiet makes no progress, and carries on at the
//!   next launch.
//! - The write does none of the slow work. The bodies were read and the
//!   files written before it began; it compares, updates and inserts.
//! - It pauses after every step ([`Pacing::pause`]).
//!
//! # A row that changes under it
//!
//! Between the read and the write a session can write to the row again (an
//! update of a settled row replaces the bodies it brings). The write only
//! takes a row whose bodies are still the text the read found, and is still
//! settled. Any other is left: whatever wrote it went through the settling
//! path. Two apps on one database can both walk it for the same reason.
//!
//! # Files and the sweep
//!
//! The files of a step exist before any row names them, which is when a
//! sweep for unused files ([`Store::remove_unreferenced_tool_images`]) would
//! take them. The settling write has the same window and the same answer
//! closes it: the write checks its files again inside its `BEGIN IMMEDIATE`
//! transaction and puts back any that went, and the sweep checks inside one
//! that no row names a file before it removes it. The launch sweep also runs
//! to its end before the walk starts (see `lib.rs`), so the two meet only
//! when a delete triggers a sweep mid-walk.
//!
//! A file that cannot be written stops the walk without moving the cursor
//! past the row, so the next launch tries again. That holds at the move,
//! and at the write too: if a sweep took a step's file and the write cannot
//! put it back (the disk filled in between, say), the step ends in front of
//! that row. A payload that is not valid base64 can never be moved; the row
//! keeps it and the cursor passes.
//!
//! Freed pages go to the database's freelist and are reused by later
//! writes. Nothing here shrinks the file.

use std::time::{Duration, Instant};

use rusqlite::{params, Connection, TransactionBehavior};

use super::deferred_log::store_log;
use super::read_lane::background_reads;
use super::tool_image_files::ToolImageDir;
use super::tool_image_settle::SettlingBodies;
use super::{Store, StoreError};

/// The terminal statuses, as `is_settled_tool_status` in `tool_bodies.rs`
/// spells them. A test holds the two together.
pub(super) const SETTLED_STATUSES: &str =
    "'completed', 'succeeded', 'success', 'failed', 'error', 'cancelled', 'canceled'";

/// How the walk is paced. [`Pacing::APP`] is what the app runs with; tests
/// shrink the steps and drop the waits.
#[derive(Clone, Copy, Debug)]
pub(super) struct Pacing {
    /// Rows one hold of a reader walks.
    pub(super) scan_rows: usize,
    /// Body text one step takes on, and so one write transaction rewrites.
    /// The row that reaches it is the step's last.
    pub(super) batch_bytes: usize,
    /// How long no queued write may have been waiting or running before a
    /// step starts or writes.
    pub(super) quiet: Duration,
    /// How often to look again while the queue is not quiet.
    pub(super) recheck: Duration,
    /// The pause after a step.
    pub(super) pause: Duration,
    /// How often the log gets the totals so far.
    pub(super) progress_every: Duration,
    /// How often the cursor is written while steps find nothing to move.
    pub(super) cursor_every: Duration,
}

impl Pacing {
    pub(super) const APP: Self = Self {
        scan_rows: 512,
        batch_bytes: 8 * 1024 * 1024,
        quiet: Duration::from_secs(2),
        recheck: Duration::from_millis(250),
        pause: Duration::from_millis(50),
        progress_every: Duration::from_secs(60),
        cursor_every: Duration::from_secs(5),
    };
}

/// What a walk did, for the log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolImageBackfill {
    /// Whether the walk reached the newest message it set out for.
    pub finished: bool,
    /// Messages walked.
    pub walked: u64,
    /// Rows whose images were moved.
    pub rows: u64,
    /// Image blocks moved.
    pub images: u64,
    /// Bytes of `acp_raw_output` and `acp_content` in those rows before.
    pub column_bytes_before: u64,
    /// And after.
    pub column_bytes_after: u64,
    /// Bytes of the moved images as files, counting a shared file for each
    /// block that names it.
    pub image_bytes: u64,
    /// Rows left alone because a session wrote to them between the read and
    /// the write.
    pub changed: u64,
    /// Write transactions.
    pub writes: u64,
    /// How long the write connection was held for them in all.
    pub write_hold: Duration,
    /// The longest it was held for one of them.
    pub longest_write_hold: Duration,
    /// Time spent waiting for the write queue to be quiet.
    pub waited: Duration,
    pub elapsed: Duration,
}

impl ToolImageBackfill {
    /// Bytes the moved rows no longer hold in `session_messages`.
    pub fn bytes_moved(&self) -> u64 {
        self.column_bytes_before
            .saturating_sub(self.column_bytes_after)
    }

    fn totals(&self) -> String {
        format!(
            "{} image(s) of {} row(s) moved, {:.1} MB out of session_messages and {:.1} MB \
             into files; {} message(s) walked in {:.1}s ({:.1}s of it waiting for writes to go \
             quiet), {} write(s) holding the write connection for {:.1} ms each on average \
             and {:.1} ms at most",
            self.images,
            self.rows,
            self.bytes_moved() as f64 / 1_048_576.0,
            self.image_bytes as f64 / 1_048_576.0,
            self.walked,
            self.elapsed.as_secs_f64(),
            self.waited.as_secs_f64(),
            self.writes,
            self.write_hold.as_secs_f64() * 1000.0 / self.writes.max(1) as f64,
            self.longest_write_hold.as_secs_f64() * 1000.0,
        ) + &match self.changed {
            0 => String::new(),
            changed => format!("; {changed} row(s) changed meanwhile and were left"),
        }
    }
}

/// A row a step read, with its images moved to files, waiting for its
/// write.
pub(super) struct StagedRow<'a> {
    id: i64,
    /// The text of each column that held an inline image, as the read found
    /// it. The write takes the row only if it still holds exactly this.
    output: Option<String>,
    content: Option<String>,
    bodies: SettlingBodies<'a>,
}

/// Where one step's write left the walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StepWritten {
    /// The cursor the step's transaction asked for: the last message the
    /// step walked, or the one in front of the row it stopped at.
    pub(super) cursor: i64,
    /// A file had gone and could not be put back. The rows before that one
    /// were written.
    pub(super) file_failed: bool,
}

/// One step's read: the rows to move, and how far it walked.
pub(super) struct Step<'a> {
    pub(super) rows: Vec<StagedRow<'a>>,
    /// The id of the last message the read walked: the cursor once the
    /// step's rows are written. `None` if there was none left to walk.
    pub(super) last_id: Option<i64>,
    pub(super) walked: u64,
    /// A file could not be written. The rows before that one are in `rows`
    /// and `last_id` stops short of it.
    pub(super) file_failed: bool,
}

impl Store {
    /// Move the images of rows that settled before migration 0053 to files,
    /// from where the last run stopped to the newest message there is now.
    /// See the module docs. `Ok(None)` when there is nothing to walk.
    ///
    /// It blocks until it is done, waiting for the write queue to be quiet
    /// as it goes, so it wants a thread of its own. Call it after the launch
    /// sweep for unused image files, not beside it.
    pub fn backfill_tool_images(&self) -> Result<Option<ToolImageBackfill>, StoreError> {
        self.backfill_tool_images_paced(&Pacing::APP, &mut || true)
    }

    /// [`Self::backfill_tool_images`] with its pacing given, and stopped
    /// before the first step for which `keep_going` says no.
    pub(super) fn backfill_tool_images_paced(
        &self,
        pacing: &Pacing,
        keep_going: &mut dyn FnMut() -> bool,
    ) -> Result<Option<ToolImageBackfill>, StoreError> {
        let Some(dir) = self.tool_image_dir.as_ref() else {
            return Ok(None);
        };
        background_reads(|| self.walk_tool_images(dir, pacing, keep_going))
    }

    fn walk_tool_images(
        &self,
        dir: &ToolImageDir,
        pacing: &Pacing,
        keep_going: &mut dyn FnMut() -> bool,
    ) -> Result<Option<ToolImageBackfill>, StoreError> {
        let (mut cursor, end): (i64, i64) = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT COALESCE((SELECT tool_image_backfill_cursor FROM app_metadata
                                  WHERE id = 1), 0),
                        COALESCE((SELECT MAX(id) FROM session_messages), 0)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
        };
        if cursor >= end {
            return Ok(None);
        }
        log::info!(
            "Moving older tool images out of session_messages into files: walking messages \
             {} to {end}",
            cursor + 1
        );
        let started = Instant::now();
        let mut done = ToolImageBackfill::default();
        let mut reported = Instant::now();
        // Where the cursor column is, and when it was last written. The
        // walk is ahead of it while steps find nothing to move.
        let mut stored_cursor = cursor;
        let mut cursor_written = Instant::now();
        let mut file_failed = false;
        while cursor < end && keep_going() {
            done.waited += self.wait_for_quiet_writes(pacing);
            let mut step = self.read_backfill_step(dir, cursor, end, pacing)?;
            done.walked += step.walked;
            let Some(last_id) = step.last_id else {
                // Nothing left up to `end`: the rows after the cursor went
                // with their sessions.
                cursor = end;
                break;
            };
            if !step.rows.is_empty() {
                done.waited += self.wait_for_quiet_writes(pacing);
                let written = self.write_backfill_step(&mut step.rows, last_id, &mut done)?;
                stored_cursor = written.cursor;
                cursor_written = Instant::now();
                if written.file_failed {
                    // The write stopped in front of a row whose file it
                    // could not keep, short of what the step walked.
                    cursor = written.cursor;
                    file_failed = true;
                    break;
                }
            }
            cursor = last_id;
            if step.file_failed {
                file_failed = true;
                break;
            }
            if stored_cursor < cursor && cursor_written.elapsed() >= pacing.cursor_every {
                self.write_backfill_cursor(cursor)?;
                stored_cursor = cursor;
                cursor_written = Instant::now();
            }
            if reported.elapsed() >= pacing.progress_every {
                done.elapsed = started.elapsed();
                log::info!(
                    "Moving older tool images, at message {cursor} of {end}: {}",
                    done.totals()
                );
                reported = Instant::now();
            }
            std::thread::sleep(pacing.pause);
        }
        if stored_cursor < cursor {
            self.write_backfill_cursor(cursor)?;
        }
        done.finished = cursor >= end;
        done.elapsed = started.elapsed();
        if file_failed {
            log::warn!(
                "Stopped moving older tool images at message {cursor} of {end}, since an image \
                 file could not be written; the next launch carries on from there. So far: {}",
                done.totals()
            );
        } else if done.finished {
            log::info!("Moved older tool images into files: {}", done.totals());
        } else {
            log::info!(
                "Stopped moving older tool images at message {cursor} of {end}: {}",
                done.totals()
            );
        }
        Ok(Some(done))
    }

    /// Wait until no queued write is waiting or running and none has been
    /// for [`Pacing::quiet`]. How long that took.
    fn wait_for_quiet_writes(&self, pacing: &Pacing) -> Duration {
        let began = Instant::now();
        while self
            .writes_quiet_for()
            .map_or(true, |quiet| quiet < pacing.quiet)
        {
            std::thread::sleep(pacing.recheck);
        }
        began.elapsed()
    }

    /// The read and the move of one step: walk the messages after `cursor`,
    /// up to `end`, and move the images of the settled rows among them to
    /// files. No row is written.
    pub(super) fn read_backfill_step<'a>(
        &self,
        dir: &'a ToolImageDir,
        cursor: i64,
        end: i64,
        pacing: &Pacing,
    ) -> Result<Step<'a>, StoreError> {
        // (id, output, content): a column only if its row is settled and it
        // can hold an inline image. Both strings are in every such block as
        // `serde_json` writes it, which is the test the settling write makes
        // of a stored body.
        let mut found: Vec<(i64, Option<String>, Option<String>)> = Vec::new();
        let mut last_id = None;
        let mut walked = 0;
        {
            let conn = self.read_conn();
            let inline_image = |column: &str| {
                format!(
                    "CASE WHEN acp_tool_status IN ({SETTLED_STATUSES})
                               AND instr({column}, '\"image\"') > 0
                               AND instr({column}, '\"data\"') > 0
                          THEN {column} END"
                )
            };
            let mut statement = conn.prepare_cached(&format!(
                "SELECT id, {}, {}
                 FROM session_messages
                 WHERE id > ?1 AND id <= ?2
                 ORDER BY id
                 LIMIT ?3",
                inline_image("acp_raw_output"),
                inline_image("acp_content"),
            ))?;
            let mut rows = statement.query(params![cursor, end, pacing.scan_rows as i64])?;
            let mut bytes = 0;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let output: Option<String> = row.get(1)?;
                let content: Option<String> = row.get(2)?;
                last_id = Some(id);
                walked += 1;
                if output.is_none() && content.is_none() {
                    continue;
                }
                bytes += output.as_ref().map_or(0, String::len);
                bytes += content.as_ref().map_or(0, String::len);
                found.push((id, output, content));
                if bytes >= pacing.batch_bytes {
                    break;
                }
            }
        }
        let mut step = Step {
            rows: Vec::with_capacity(found.len()),
            last_id,
            walked,
            file_failed: false,
        };
        let mut before = cursor;
        for (id, output, content) in found {
            let (bodies, all_moved) =
                SettlingBodies::of_stored(dir, output.as_deref(), content.as_deref());
            if !all_moved {
                // Leave this row and everything after it for the next run.
                step.file_failed = true;
                step.last_id = Some(before);
                break;
            }
            before = id;
            if bodies.has_images() {
                step.rows.push(StagedRow {
                    id,
                    output,
                    content,
                    bodies,
                });
            }
        }
        Ok(step)
    }

    /// The write of one step: one transaction that takes each staged row
    /// that has not changed since it was read, and moves the cursor to
    /// `cursor`.
    ///
    /// If a row's file has gone and cannot be put back, the step ends
    /// there: the rows before it are written, and the cursor stops in front
    /// of it and not at `cursor` (see [`StepWritten`]).
    pub(super) fn write_backfill_step(
        &self,
        rows: &mut [StagedRow<'_>],
        mut cursor: i64,
        done: &mut ToolImageBackfill,
    ) -> Result<StepWritten, StoreError> {
        let mut file_failed = false;
        let mut written = ToolImageBackfill::default();
        let mut conn = self.conn.lock().unwrap();
        let held = Instant::now();
        // Immediate, so the files are checked and the rows written with no
        // sweep of unused files in between (see `tool_image_settle.rs`).
        let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for row in rows {
            // A row that fails is undone alone and passed over.
            let savepoint = tx.savepoint()?;
            match write_backfilled_row(&savepoint, row) {
                Ok(RowWritten::Moved { before, after }) => {
                    savepoint.commit()?;
                    let (images, image_bytes) = row.bodies.moved();
                    written.rows += 1;
                    written.images += images as u64;
                    written.image_bytes += image_bytes;
                    written.column_bytes_before += before;
                    written.column_bytes_after += after;
                }
                Ok(RowWritten::Changed) => written.changed += 1,
                Ok(RowWritten::FileLost) => {
                    // Leave this row and everything after it for the next
                    // run, as the read does when it cannot write a file.
                    // The messages between the row before and this one were
                    // walked and had nothing to move.
                    file_failed = true;
                    cursor = cursor.min(row.id - 1);
                    break;
                }
                Err(e) => store_log!(
                    Warn,
                    "Couldn't move the images of message {} to files; it keeps them inline: {e}",
                    row.id
                ),
            }
        }
        set_backfill_cursor(&tx, cursor)?;
        tx.commit()?;
        drop(conn);
        let held = held.elapsed();
        done.rows += written.rows;
        done.images += written.images;
        done.image_bytes += written.image_bytes;
        done.column_bytes_before += written.column_bytes_before;
        done.column_bytes_after += written.column_bytes_after;
        done.changed += written.changed;
        done.writes += 1;
        done.write_hold += held;
        done.longest_write_hold = done.longest_write_hold.max(held);
        Ok(StepWritten {
            cursor,
            file_failed,
        })
    }

    fn write_backfill_cursor(&self, cursor: i64) -> Result<(), StoreError> {
        set_backfill_cursor(&self.conn.lock().unwrap(), cursor)
    }
}

/// Never backwards: another app on the same database may be further on.
fn set_backfill_cursor(conn: &Connection, cursor: i64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE app_metadata SET tool_image_backfill_cursor = ?1
         WHERE id = 1 AND tool_image_backfill_cursor < ?1",
        params![cursor],
    )?;
    Ok(())
}

/// What became of one staged row at its write.
enum RowWritten {
    /// Its bodies were swapped. The bytes of the two columns before and
    /// after.
    Moved { before: u64, after: u64 },
    /// It is no longer settled, or no longer holds the text that was
    /// rewritten, and was left alone. Whatever wrote it went through the
    /// settling path, so the walk is done with it.
    Changed,
    /// One of its files had gone and could not be put back. Nothing of the
    /// row was written, and the walk is not done with it.
    FileLost,
}

/// Swap one row's bodies for the rewritten ones and record its blocks, if
/// its files are all there and the row is still settled and still holds the
/// text that was rewritten.
fn write_backfilled_row(
    conn: &Connection,
    row: &mut StagedRow<'_>,
) -> Result<RowWritten, StoreError> {
    if !row.bodies.confirm_files() {
        return Ok(RowWritten::FileLost);
    }
    let output = row.bodies.output_json();
    let content = row.bodies.content_json();
    if output.is_none() && content.is_none() {
        return Ok(RowWritten::Changed);
    }
    // A column is compared only if it is being replaced.
    let changed = conn.execute(
        &format!(
            "UPDATE session_messages
             SET acp_raw_output = COALESCE(?2, acp_raw_output),
                 acp_content = COALESCE(?3, acp_content)
             WHERE id = ?1
               AND acp_tool_status IN ({SETTLED_STATUSES})
               AND (?2 IS NULL OR acp_raw_output = ?4)
               AND (?3 IS NULL OR acp_content = ?5)"
        ),
        params![row.id, output, content, row.output, row.content],
    )?;
    if changed == 0 {
        return Ok(RowWritten::Changed);
    }
    row.bodies.record_insert(conn, row.id)?;
    let len = |text: &Option<String>| text.as_ref().map_or(0, String::len) as u64;
    let before = [(&output, &row.output), (&content, &row.content)]
        .iter()
        .filter(|(new, _)| new.is_some())
        .map(|(_, old)| len(old))
        .sum();
    Ok(RowWritten::Moved {
        before,
        after: len(&output) + len(&content),
    })
}
