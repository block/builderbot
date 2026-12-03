//! WAL checkpoints, timed.
//!
//! A checkpoint copies pages from the WAL into the database file and syncs
//! it, so on a busy disk it can take seconds. Who pays for that depends on
//! where it runs (see [`crate::store::checkpointer`]):
//!
//! - **On the checkpoint thread**, which is where the store runs them. No
//!   write waits on it, so the time shows in no lock hold. Each one has a
//!   line of its own, a warning when it is slow, with the thread's CPU time
//!   and, if the thread was late getting to it, how late: a checkpoint
//!   thread that is not being run falls behind without any one checkpoint
//!   being slow.
//! - **Inside a commit**, on the committing thread with the write
//!   connection held, once the WAL has outgrown what the thread keeps it
//!   to (or there is no thread). That time is the commit's, and every
//!   other write waits for it. It is added to the committing thread's
//!   running total ([`totals`]), which a lock hold reads before and after
//!   to say how much of it was checkpoint ([`super::HoldStats`]), and the
//!   line says "at commit". A hold that reports no checkpoint did not pay
//!   for one.
//!
//! This module is the totals and the wording. Nothing here logs: a
//! checkpoint at commit runs with the write connection held, and its line
//! has to wait for the release (see [`crate::store::deferred_log`]).

use std::cell::Cell;
use std::ffi::c_int;
use std::time::Duration;

/// A checkpoint at least this long is logged as a warning, and so is one
/// the checkpoint thread began this long after it was asked for.
pub(in crate::store) const SLOW_CHECKPOINT: Duration = Duration::from_millis(250);

/// Checkpoints run inside commits on one thread since it started.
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
    /// A checkpoint at commit runs on the thread whose commit it is, which
    /// is the thread holding the connection's lock.
    static TOTALS: Cell<CheckpointTotals> = const { Cell::new(CheckpointTotals {
        count: 0,
        time: Duration::ZERO,
    }) };
}

/// The checkpoints the calling thread's commits have run so far.
pub(in crate::store) fn totals() -> CheckpointTotals {
    TOTALS.with(Cell::get)
}

/// The calling thread's commit ran a checkpoint that cost it `took`.
pub(in crate::store) fn add_to_totals(took: Duration) {
    TOTALS.with(|totals| {
        let mut now = totals.get();
        now.count += 1;
        now.time += took;
        totals.set(now);
    });
}

/// What a passive checkpoint did, as SQLite reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::store) struct Frames {
    /// Frames in the WAL when the checkpoint began.
    pub(in crate::store) wal_frames: u32,
    /// How many of them are now in the database file. Fewer than
    /// `wal_frames` when a reader still needs the rest.
    pub(in crate::store) checkpointed: u32,
}

/// What a checkpoint call returned: the frames it reported, or why it
/// failed. SQLite reports -1 for a database with no WAL, which reads as no
/// frames.
pub(in crate::store) fn outcome(
    result: rusqlite::Result<(c_int, c_int)>,
) -> Result<Frames, String> {
    let frames = |count: c_int| u32::try_from(count).unwrap_or(0);
    match result {
        Ok((wal_frames, checkpointed)) => Ok(Frames {
            wal_frames: frames(wal_frames),
            checkpointed: frames(checkpointed),
        }),
        Err(e) => Err(e.to_string()),
    }
}

/// Where a checkpoint ran, with what only that place can say about it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::store) enum Ran {
    /// On the checkpoint thread.
    OnThread {
        /// CPU time the thread used for it, where that can be read.
        cpu: Option<Duration>,
        /// How long after the commit that asked for it the thread began
        /// it, when it was asked for at once.
        late: Option<Duration>,
    },
    /// Inside a commit.
    AtCommit {
        /// How long the commit waited for the checkpoint thread's own pass
        /// to end before it could begin.
        waited: Duration,
    },
}

/// One checkpoint, for its log line.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::store) struct Checkpoint {
    pub(in crate::store) ran: Ran,
    /// How long it took. At a commit that includes the wait for the
    /// thread's pass: all of it was the commit's.
    pub(in crate::store) took: Duration,
    /// Frames in the WAL at the commit it was for.
    pub(in crate::store) wal_pages: u32,
    pub(in crate::store) outcome: Result<Frames, String>,
}

impl Checkpoint {
    /// Whether the line is a warning: `slow` or longer, or begun that late.
    pub(in crate::store) fn is_slow(&self, slow: Duration) -> bool {
        let late = match self.ran {
            Ran::OnThread { late, .. } => late.unwrap_or_default(),
            Ran::AtCommit { .. } => Duration::ZERO,
        };
        self.took >= slow || late >= slow
    }

    /// The line, without the "Slow " a warning starts with.
    pub(in crate::store) fn report(&self) -> String {
        let outcome = match &self.outcome {
            Ok(frames) => format!(
                "{} of {} frames checkpointed",
                frames.checkpointed, frames.wal_frames
            ),
            Err(e) => format!("failed: {e}"),
        };
        let took = self.took.as_secs_f64();
        let wal_pages = self.wal_pages;
        match self.ran {
            Ran::OnThread { cpu, late } => {
                let cpu = cpu
                    .map(|cpu| format!(" ({:.3}s on CPU)", cpu.as_secs_f64()))
                    .unwrap_or_default();
                let late = late
                    .filter(|late| *late >= Duration::from_millis(1))
                    .map(|late| {
                        format!(
                            ", begun {:.3}s after the commit that asked for it",
                            late.as_secs_f64()
                        )
                    })
                    .unwrap_or_default();
                format!(
                    "store checkpoint: {took:.3}s{cpu} with the WAL at {wal_pages} pages, \
                     {outcome}{late}"
                )
            }
            Ran::AtCommit { waited } => {
                let waited = if waited >= Duration::from_millis(1) {
                    format!(
                        " ({:.3}s of it waiting for the checkpoint thread's pass)",
                        waited.as_secs_f64()
                    )
                } else {
                    String::new()
                };
                format!(
                    "store checkpoint at commit: {took:.3}s{waited} with the WAL at {wal_pages} \
                     pages, {outcome}"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on_thread(took_ms: u64, late: Option<Duration>) -> Checkpoint {
        Checkpoint {
            ran: Ran::OnThread {
                cpu: Some(Duration::from_millis(12)),
                late,
            },
            took: Duration::from_millis(took_ms),
            wal_pages: 1480,
            outcome: Ok(Frames {
                wal_frames: 1480,
                checkpointed: 1200,
            }),
        }
    }

    #[test]
    fn a_checkpoint_on_the_thread_reports_its_time_cpu_and_frames() {
        assert_eq!(
            on_thread(3210, None).report(),
            "store checkpoint: 3.210s (0.012s on CPU) with the WAL at 1480 pages, 1200 of 1480 \
             frames checkpointed"
        );
        let failed = Checkpoint {
            ran: Ran::OnThread {
                cpu: None,
                late: None,
            },
            took: Duration::from_millis(5),
            wal_pages: 1000,
            outcome: Err("database is locked".to_string()),
        };
        assert_eq!(
            failed.report(),
            "store checkpoint: 0.005s with the WAL at 1000 pages, failed: database is locked"
        );
    }

    /// A thread that is not being run is late to its checkpoints, and each
    /// one may still be quick: the lateness is what says it fell behind.
    #[test]
    fn a_checkpoint_the_thread_was_late_to_says_how_late_and_is_slow() {
        let late = on_thread(4, Some(Duration::from_millis(2100)));
        assert_eq!(
            late.report(),
            "store checkpoint: 0.004s (0.012s on CPU) with the WAL at 1480 pages, 1200 of 1480 \
             frames checkpointed, begun 2.100s after the commit that asked for it"
        );
        assert!(late.is_slow(SLOW_CHECKPOINT));
        // On time and quick is neither.
        let prompt = on_thread(4, Some(Duration::from_micros(80)));
        assert!(!prompt.is_slow(SLOW_CHECKPOINT));
        assert!(!prompt.report().contains("begun"), "{}", prompt.report());
        assert!(on_thread(250, None).is_slow(SLOW_CHECKPOINT));
    }

    #[test]
    fn a_checkpoint_at_commit_says_so_and_what_it_waited_for() {
        let at_commit = |waited_ms: u64| Checkpoint {
            ran: Ran::AtCommit {
                waited: Duration::from_millis(waited_ms),
            },
            took: Duration::from_millis(1900),
            wal_pages: 4003,
            outcome: Ok(Frames {
                wal_frames: 4003,
                checkpointed: 4003,
            }),
        };
        assert_eq!(
            at_commit(0).report(),
            "store checkpoint at commit: 1.900s with the WAL at 4003 pages, 4003 of 4003 frames \
             checkpointed"
        );
        assert_eq!(
            at_commit(1650).report(),
            "store checkpoint at commit: 1.900s (1.650s of it waiting for the checkpoint \
             thread's pass) with the WAL at 4003 pages, 4003 of 4003 frames checkpointed"
        );
        assert!(at_commit(0).is_slow(SLOW_CHECKPOINT));
    }

    #[test]
    fn what_sqlite_reports_for_no_wal_reads_as_no_frames() {
        assert_eq!(
            outcome(Ok((-1, -1))),
            Ok(Frames {
                wal_frames: 0,
                checkpointed: 0,
            })
        );
        assert_eq!(
            outcome(Ok((1480, 1200))),
            Ok(Frames {
                wal_frames: 1480,
                checkpointed: 1200,
            })
        );
    }

    #[test]
    fn totals_are_the_calling_threads_own() {
        let before = totals();
        add_to_totals(Duration::from_millis(30));
        add_to_totals(Duration::from_millis(20));
        assert_eq!(
            totals().since(&before),
            CheckpointTotals {
                count: 2,
                time: Duration::from_millis(50),
            }
        );
        let elsewhere = std::thread::spawn(totals).join().unwrap();
        assert_eq!(elsewhere, CheckpointTotals::default());
    }
}
