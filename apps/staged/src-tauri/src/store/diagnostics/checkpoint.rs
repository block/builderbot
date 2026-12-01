//! WAL checkpoints, timed.
//!
//! In WAL mode a commit that leaves the WAL at or over a page limit runs a
//! passive checkpoint before it returns, inside the committing statement
//! and so inside that write's hold on the write connection. A checkpoint
//! copies pages into the database file and syncs it, so on a busy disk it
//! can be the whole of a slow write, and nothing said so.
//!
//! SQLite's automatic checkpoint is itself a WAL hook, and a connection has
//! one hook. [`install`] puts ours in its place: it does what the automatic
//! one does (a passive checkpoint once the WAL reaches the limit, errors
//! ignored) and times it. Each checkpoint is logged, as a warning when it
//! is slow, and added to the committing thread's running total, which a
//! lock hold reads before and after to say how much of it was checkpoint
//! ([`super::HoldStats`]).
//!
//! `PRAGMA wal_autocheckpoint` reinstalls SQLite's own hook, so it must not
//! be run on a connection after [`install`].

use std::cell::Cell;
use std::ffi::c_int;
use std::time::{Duration, Instant};

use rusqlite::hooks::Wal;
use rusqlite::Connection;

/// A checkpoint at least this long is logged as a warning.
const SLOW_CHECKPOINT: Duration = Duration::from_millis(250);

/// Checkpoints run on one thread since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(in crate::store) struct CheckpointTotals {
    pub(in crate::store) count: u64,
    pub(in crate::store) time: Duration,
}

impl CheckpointTotals {
    /// What was added since `earlier`, a reading from the same thread.
    pub(in crate::store) fn since(&self, earlier: &CheckpointTotals) -> CheckpointTotals {
        CheckpointTotals {
            count: self.count.saturating_sub(earlier.count),
            time: self.time.saturating_sub(earlier.time),
        }
    }
}

thread_local! {
    /// A checkpoint runs on the thread whose commit triggered it, which is
    /// the thread holding the connection's lock.
    static TOTALS: Cell<CheckpointTotals> = const { Cell::new(CheckpointTotals {
        count: 0,
        time: Duration::ZERO,
    }) };
}

/// The calling thread's checkpoints so far.
pub(in crate::store) fn totals() -> CheckpointTotals {
    TOTALS.with(Cell::get)
}

/// Checkpoint `conn`'s WAL at each commit that leaves it at `limit_pages`
/// or more, timing each one. Replaces SQLite's automatic checkpoint, which
/// does the same untimed.
pub(in crate::store) fn install(conn: &mut Connection, limit_pages: i64) -> rusqlite::Result<()> {
    conn.wal_hook(Some(move |wal: &mut Wal, wal_pages: c_int| {
        if i64::from(wal_pages) >= limit_pages {
            checkpoint(wal, wal_pages);
        }
        // Like SQLite's own hook, never fail the commit, which has already
        // happened: what was not checkpointed now is at the next commit.
        Ok(())
    }))
}

fn checkpoint(wal: &mut Wal, wal_pages: c_int) {
    let started = Instant::now();
    let result = wal.checkpoint_v2(rusqlite::wal::CheckpointMode::PASSIVE);
    let took = started.elapsed();
    TOTALS.with(|totals| {
        let mut now = totals.get();
        now.count += 1;
        now.time += took;
        totals.set(now);
    });
    let outcome = match result {
        Ok((wal_frames, checkpointed)) => Ok(Frames {
            wal_frames: i64::from(wal_frames),
            checkpointed: i64::from(checkpointed),
        }),
        Err(e) => Err(e.to_string()),
    };
    let text = report(took, i64::from(wal_pages), &outcome);
    if took >= SLOW_CHECKPOINT {
        log::warn!("Slow {text}");
    } else {
        log::debug!("{text}");
    }
}

/// What a passive checkpoint reported.
struct Frames {
    /// Frames in the WAL.
    wal_frames: i64,
    /// How many of them are now in the database file. Fewer than
    /// `wal_frames` when a reader still needs the rest.
    checkpointed: i64,
}

fn report(took: Duration, wal_pages: i64, outcome: &Result<Frames, String>) -> String {
    let outcome = match outcome {
        Ok(frames) => format!(
            "{} of {} frames checkpointed",
            frames.checkpointed, frames.wal_frames
        ),
        Err(e) => format!("failed: {e}"),
    };
    format!(
        "store checkpoint: {:.3}s with the WAL at {wal_pages} pages, {outcome}",
        took.as_secs_f64()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkpoint_reports_its_time_and_frames() {
        assert_eq!(
            report(
                Duration::from_millis(3210),
                1480,
                &Ok(Frames {
                    wal_frames: 1480,
                    checkpointed: 1200,
                })
            ),
            "store checkpoint: 3.210s with the WAL at 1480 pages, 1200 of 1480 frames checkpointed"
        );
        assert_eq!(
            report(
                Duration::from_millis(5),
                1000,
                &Err("database is locked".to_string())
            ),
            "store checkpoint: 0.005s with the WAL at 1000 pages, failed: database is locked"
        );
    }

    fn wal_connection(dir: &tempfile::TempDir) -> Connection {
        let conn = Connection::open(dir.path().join("checkpoint.db")).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, body BLOB)")
            .unwrap();
        conn
    }

    fn wal_bytes(dir: &tempfile::TempDir) -> u64 {
        std::fs::metadata(dir.path().join("checkpoint.db-wal")).map_or(0, |meta| meta.len())
    }

    /// The hook stands in for SQLite's automatic checkpoint: commits past
    /// the limit are checkpointed and counted on this thread, and commits
    /// under it are not.
    #[test]
    fn commits_past_the_limit_are_checkpointed_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = wal_connection(&dir);
        install(&mut conn, 8).unwrap();
        let before = totals();

        // One small row: a page or two of WAL, under the limit.
        conn.execute("INSERT INTO t (body) VALUES (zeroblob(100))", [])
            .unwrap();
        assert_eq!(totals().since(&before).count, 0);

        // 40 pages of blob: over it.
        conn.execute("INSERT INTO t (body) VALUES (zeroblob(163840))", [])
            .unwrap();
        let after = totals().since(&before);
        assert_eq!(after.count, 1);

        // The checkpoint moved every frame into the database file, so the
        // next commit starts the WAL again from its first frame instead of
        // growing it.
        let grown = wal_bytes(&dir);
        conn.execute("INSERT INTO t (body) VALUES (zeroblob(100))", [])
            .unwrap();
        assert_eq!(wal_bytes(&dir), grown, "the WAL was reused, not extended");
        assert_eq!(totals().since(&before).count, 1);

        // Another thread's totals are its own.
        let elsewhere = std::thread::spawn(totals).join().unwrap();
        assert_eq!(elsewhere, CheckpointTotals::default());
    }

    /// Without the hook or SQLite's own, nothing checkpoints: the test
    /// above would pass vacuously if commits were checkpointed some other
    /// way.
    #[test]
    fn a_limit_never_reached_never_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = wal_connection(&dir);
        install(&mut conn, i64::MAX).unwrap();
        let before = totals();
        conn.execute("INSERT INTO t (body) VALUES (zeroblob(163840))", [])
            .unwrap();
        let grown = wal_bytes(&dir);
        conn.execute("INSERT INTO t (body) VALUES (zeroblob(163840))", [])
            .unwrap();
        assert!(wal_bytes(&dir) > grown, "the WAL kept growing");
        assert_eq!(totals().since(&before).count, 0);
    }
}
