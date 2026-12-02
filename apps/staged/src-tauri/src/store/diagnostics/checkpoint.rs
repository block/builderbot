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
//! The hook runs with the write connection held, so it does not call the
//! logger: a log call that blocked there kept the connection, and every
//! other write waited on a checkpoint that had long finished. Its line is
//! written once the connection is released (see
//! [`crate::store::deferred_log`]).
//!
//! `PRAGMA wal_autocheckpoint` reinstalls SQLite's own hook, so it must not
//! be run on a connection after [`install`].

use std::cell::Cell;
use std::ffi::c_int;
use std::time::{Duration, Instant};

use rusqlite::hooks::Wal;
use rusqlite::Connection;

use crate::store::deferred_log::store_log;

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
    install_reporting_slow_at(conn, limit_pages, SLOW_CHECKPOINT)
}

/// [`install`], with a checkpoint of `slow` or longer logged as a warning.
fn install_reporting_slow_at(
    conn: &mut Connection,
    limit_pages: i64,
    slow: Duration,
) -> rusqlite::Result<()> {
    conn.wal_hook(Some(move |wal: &mut Wal, wal_pages: c_int| {
        if i64::from(wal_pages) >= limit_pages {
            checkpoint(wal, wal_pages, slow);
        }
        // Like SQLite's own hook, never fail the commit, which has already
        // happened: what was not checkpointed now is at the next commit.
        Ok(())
    }))
}

fn checkpoint(wal: &mut Wal, wal_pages: c_int, slow: Duration) {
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
    // Not `log::warn!`: the connection is held here (see the module docs).
    if took >= slow {
        store_log!(Warn, "Slow {text}");
    } else {
        store_log!(Debug, "{text}");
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

    /// The slow-checkpoint warning is made inside the commit, with the write
    /// connection held, and written only after the connection is released:
    /// a logger that blocks must not block the store's writes with it.
    #[test]
    fn a_slow_checkpoint_is_reported_after_the_connection_is_released() {
        use crate::store::deferred_log::capture;
        use crate::store::timed_lock::TimedMutex;
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let mut conn = wal_connection(&dir);
        // Every checkpoint is slow.
        install_reporting_slow_at(&mut conn, 8, Duration::ZERO).unwrap();
        let lock = Arc::new(TimedMutex::new(conn, "the write connection"));

        // Each line the logger is given, and whether the connection was
        // free to take at that moment.
        let written: Rc<RefCell<Vec<(log::Level, String, bool)>>> = Rc::default();
        let _capturing = capture::lines({
            let lock = Arc::clone(&lock);
            let written = Rc::clone(&written);
            move |level, line| {
                let free = lock.try_lock().is_some();
                written.borrow_mut().push((level, line.to_string(), free));
            }
        });

        let conn = lock.lock().unwrap();
        let before = totals();
        conn.execute("INSERT INTO t (body) VALUES (zeroblob(163840))", [])
            .unwrap();
        assert_eq!(totals().since(&before).count, 1, "the commit checkpointed");
        assert!(
            written.borrow().is_empty(),
            "nothing is logged while the connection is held: {:?}",
            written.borrow()
        );

        drop(conn);
        let written = written.borrow();
        assert!(
            written.iter().all(|(_, _, free)| *free),
            "the connection was released before anything was written: {written:?}"
        );
        // On a loaded machine the hold itself can be slow and say so too.
        let checkpoints: Vec<_> = written
            .iter()
            .filter(|(_, line, _)| line.contains("store checkpoint: "))
            .collect();
        let [(level, line, _)] = checkpoints.as_slice() else {
            panic!("one line for the one checkpoint: {written:?}");
        };
        assert_eq!(*level, log::Level::Warn);
        assert!(line.starts_with("Slow store checkpoint: "), "{line}");
        assert!(line.ends_with(" frames checkpointed"), "{line}");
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
