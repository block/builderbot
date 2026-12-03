//! WAL checkpoints, off the commit.
//!
//! In WAL mode a commit appends pages to the WAL, and a checkpoint later
//! copies them into the database file and syncs it. With
//! `synchronous=NORMAL` that sync is the only one the store makes. SQLite
//! runs the checkpoint inside the commit that takes the WAL to 1,000
//! pages: on the committing thread, with the write connection held. On a
//! busy disk it takes seconds (6.5 s on 2026-12-02), and every other write
//! in the app waits behind it.
//!
//! Here the commit only notes how large the WAL is, and a thread with a
//! connection of its own, `store-checkpoint`, runs the checkpoint. A
//! passive checkpoint on another connection does not take the write
//! connection, and SQLite lets a writer go on appending to the WAL while
//! it runs, so a write no longer pays for the copy or the sync.
//!
//! - **When.** At the WAL size it always was, and again while frames are
//!   left: the rules are in [`schedule`].
//! - **The WAL stays bounded.** A checkpoint that does not hold up the
//!   writer cannot promise to finish: the writer may append faster than
//!   the thread copies, the thread may not be run at all, and the WAL
//!   starts again from its first frame only when a commit begins with
//!   every frame copied. So once the WAL is at a second, larger size a
//!   commit checkpoints it itself, as every commit past the limit used
//!   to, after waiting for a pass the thread is in the middle of. The
//!   writer is held up for that one, which is the price of the bound.
//!   With the writer stopped the checkpoint copies every frame, and the
//!   next commit starts the WAL again, so the WAL holds at most that size
//!   and one commit however far behind the thread is; a commit that
//!   begins while a read is in progress appends instead, and the one
//!   after it starts the WAL again. The thread has usually copied all but
//!   the last few frames by then, so what the commit pays for is small.
//! - **Readers.** A passive checkpoint copies nothing that a read still in
//!   progress has not seen, on the thread or in a commit, and no
//!   checkpoint of any kind can. While a read holds its snapshot the WAL
//!   grows as it always did; the thread comes back for the rest (rule 3)
//!   and the WAL starts again once the read is over. Waiting for the
//!   reader instead would stop every write for as long as the read took.
//! - **No thread.** If the thread cannot be started, or cannot open its
//!   connection, or dies, commits checkpoint at the first limit: what
//!   SQLite does by default. The same for a database with no file to open
//!   a second connection on.
//! - **Started when needed.** The thread starts at the first commit that
//!   reaches the limit, so a store that never writes that much (most test
//!   stores) has no such thread and no extra connection.
//! - **Ends with the write connection.** The hook owns the
//!   [`Checkpointer`], and SQLite drops the hook when the connection
//!   closes. The drop waits for the thread, which finishes the pass it is
//!   on and closes its connection first; nothing is interrupted. The
//!   write connection then closes after it, and is the one that removes
//!   the WAL if it is the database's last.
//! - **Priority.** The thread runs at utility QoS (see
//!   [`super::thread_qos`]). A commit that has to wait for its pass waits
//!   on a mutex, whose owner macOS runs at the priority of the thread
//!   waiting for it.
//! - **Two locks, never nested the wrong way.** The state is locked for a
//!   few instructions at a time, by the commit and by the thread. The pass
//!   lock is held across a checkpoint. The thread takes neither while it
//!   holds the other, takes no store connection but its own, and logs
//!   with nothing held. A commit holds the write connection throughout
//!   and so logs through [`store_log!`].
//!
//! The hook replaces SQLite's automatic checkpoint, which is itself a WAL
//! hook: a connection has one. `PRAGMA wal_autocheckpoint` reinstalls
//! SQLite's own, so it must not be run on a connection after [`install`].

use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::hooks::Wal;
use rusqlite::wal::CheckpointMode;
use rusqlite::{Connection, OpenFlags};

pub(super) use self::schedule::Limits;
use self::schedule::{Due, Schedule};
use super::deferred_log::store_log;
use super::diagnostics::checkpoint::{self, Checkpoint, Ran};
use super::diagnostics::{self, process_usage};
use super::thread_qos::{self, Qos};

mod schedule;
#[cfg(test)]
mod tests;

/// The checkpoint thread's name, as slow reports give it.
const THREAD_NAME: &str = "store-checkpoint";

/// How a connection's WAL is checkpointed.
#[derive(Debug, Clone, Copy)]
pub(super) struct Settings {
    pub(super) limits: Limits,
    /// A checkpoint this long, or begun this late, is logged as a warning.
    pub(super) slow: Duration,
    /// How long the thread's connection retries a locked database. A
    /// passive checkpoint never waits for a lock; opening the connection
    /// can.
    pub(super) busy_timeout: Duration,
}

/// Have `conn`'s WAL checkpointed as the module docs say: by a thread with
/// its own connection to `database`, and by `conn`'s commits past the
/// backstop. With no `database` there is no thread, and commits checkpoint
/// at the limit.
///
/// Replaces SQLite's automatic checkpoint. What is returned is the
/// bookkeeping the hook and the thread share, for tests to watch.
pub(super) fn install(
    conn: &mut Connection,
    database: Option<PathBuf>,
    settings: Settings,
) -> rusqlite::Result<Arc<Checkpoints>> {
    let checkpoints = Arc::new(Checkpoints::new(settings.limits, database.is_some()));
    let checkpointer = Checkpointer {
        checkpoints: Arc::clone(&checkpoints),
        database,
        settings,
    };
    conn.wal_hook(Some(move |wal: &mut Wal, wal_pages: c_int| {
        checkpointer.committed(wal, wal_pages);
        // Like SQLite's own hook, never fail the commit, which has already
        // happened: what was not checkpointed now is later.
        Ok(())
    }))?;
    Ok(checkpoints)
}

/// What the commit hook and the checkpoint thread share.
pub(super) struct Checkpoints {
    state: Mutex<State>,
    /// Signalled, under `state`, when a pass falls due sooner than the
    /// thread is waiting for, and when the connection closes.
    wake: Condvar,
    /// Held across each checkpoint, the thread's and a commit's alike, so
    /// a commit that has to checkpoint waits for the thread's pass to end
    /// and is not refused by SQLite, which lets one checkpoint run at a
    /// time and fails a second outright.
    pass: Mutex<()>,
    /// Signalled, under `state`, when a checkpoint ends or the thread does.
    #[cfg(test)]
    changed: Condvar,
}

struct State {
    schedule: Schedule,
    thread: Thread,
    /// The write connection is closing: the thread stops after the pass it
    /// is on.
    closed: bool,
    /// The thread is waiting with nothing due, and wants waking when a
    /// commit gives it something to wait for.
    parked: bool,
    /// When a commit first found a pass due at once, until the thread
    /// begins it.
    asked_at: Option<Instant>,
    /// Commits are checkpointing because the WAL reached the backstop, and
    /// the log has been told. Cleared when the WAL is smaller again.
    behind: bool,
    #[cfg(test)]
    probe: tests::Probe,
}

enum Thread {
    /// No commit has reached the limit yet.
    NotStarted,
    Running(JoinHandle<()>),
    /// There is no thread, or no longer: commits checkpoint for themselves.
    Gone,
}

impl Checkpoints {
    fn new(limits: Limits, has_database: bool) -> Self {
        Self {
            state: Mutex::new(State {
                schedule: Schedule::new(limits),
                thread: if has_database {
                    Thread::NotStarted
                } else {
                    Thread::Gone
                },
                closed: false,
                parked: false,
                asked_at: None,
                behind: false,
                #[cfg(test)]
                probe: tests::Probe::default(),
            }),
            wake: Condvar::new(),
            pass: Mutex::new(()),
            #[cfg(test)]
            changed: Condvar::new(),
        }
    }

    /// A panic under either lock leaves nothing half done that the next
    /// holder cannot use: the state is counts, and the pass lock guards
    /// nothing.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_pass(&self) -> MutexGuard<'_, ()> {
        self.pass.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for the thread's next pass to fall due and begin it. `None`
    /// once the connection is closing.
    fn next_pass(&self) -> Option<Pass> {
        let mut state = self.lock();
        loop {
            if state.closed {
                return None;
            }
            #[cfg(test)]
            if state.probe.paused {
                state = self.wait(state);
                continue;
            }
            match state.schedule.due() {
                Due::Now => break,
                Due::At(when) => {
                    let now = Instant::now();
                    if when <= now {
                        break;
                    }
                    state = self
                        .wake
                        .wait_timeout(state, when - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                Due::Never => {
                    state.parked = true;
                    state = self.wait(state);
                    state.parked = false;
                }
            }
        }
        let late = state.asked_at.take().map(|asked| asked.elapsed());
        Some(Pass {
            wal_pages: state.schedule.began(),
            late,
        })
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.wake
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A checkpoint ended, with `outcome`.
    fn ended(&self, checkpoint: &Checkpoint) {
        let mut state = self.lock();
        state
            .schedule
            .ended(Instant::now(), checkpoint.outcome.as_ref().ok().copied());
        #[cfg(test)]
        {
            state.probe.ended(checkpoint);
            self.changed.notify_all();
        }
    }
}

/// A pass the thread has been given to make.
struct Pass {
    /// Frames in the WAL at the last commit before it.
    wal_pages: u32,
    /// How long ago a commit asked for it, if one asked for it at once.
    late: Option<Duration>,
}

/// The write connection's end of its checkpoints: what its WAL hook calls
/// at each commit. Owned by the hook, and so dropped when the connection
/// closes, which ends the thread.
struct Checkpointer {
    checkpoints: Arc<Checkpoints>,
    /// The database file the thread opens. `None` if there is none.
    database: Option<PathBuf>,
    settings: Settings,
}

impl Checkpointer {
    /// A commit left `wal_pages` in the WAL. Called inside the committing
    /// statement, with the write connection held.
    fn committed(&self, wal: &mut Wal, wal_pages: c_int) {
        let wal_pages = u32::try_from(wal_pages).unwrap_or(0);
        let behind = {
            let mut state = self.checkpoints.lock();
            state.schedule.committed(wal_pages);
            if !state.schedule.commit_checkpoints() {
                state.behind = false;
            }
            if !state.schedule.at_limit() {
                return;
            }
            if self.thread_runs(&mut state) {
                match state.schedule.due() {
                    Due::Now => {
                        state.asked_at.get_or_insert_with(Instant::now);
                        self.checkpoints.wake.notify_one();
                    }
                    Due::At(_) if state.parked => self.checkpoints.wake.notify_one(),
                    Due::At(_) | Due::Never => {}
                }
                if !state.schedule.commit_checkpoints() {
                    return;
                }
                (!std::mem::replace(&mut state.behind, true)).then(|| {
                    format!(
                        "The store's WAL is at {wal_pages} pages, {} of them checkpointed: the \
                         checkpoint thread has not kept it under {}, so commits checkpoint it \
                         themselves until it starts again",
                        state.schedule.checkpointed(),
                        state.schedule.commit_frames()
                    )
                })
            } else {
                None
            }
        };
        // The write connection is held: nothing here goes to the logger
        // until it is released (see the module docs).
        if let Some(behind) = behind {
            store_log!(Warn, "{behind}");
        }
        self.checkpoint_at_commit(wal, wal_pages);
    }

    /// Whether there is a checkpoint thread, starting it if this is the
    /// first commit to want one.
    fn thread_runs(&self, state: &mut State) -> bool {
        match state.thread {
            Thread::Running(_) => return true,
            Thread::Gone => return false,
            Thread::NotStarted => {}
        }
        let Some(database) = self.database.clone() else {
            state.thread = Thread::Gone;
            return false;
        };
        let checkpoints = Arc::clone(&self.checkpoints);
        let settings = self.settings;
        // Spawned with the state locked, so the thread finds itself
        // recorded as running when it first looks.
        let spawned = std::thread::Builder::new()
            .name(THREAD_NAME.to_string())
            .spawn(move || run(&checkpoints, &database, settings));
        match spawned {
            Ok(thread) => {
                state.thread = Thread::Running(thread);
                true
            }
            Err(e) => {
                state.thread = Thread::Gone;
                store_log!(
                    Error,
                    "Couldn't start the store's checkpoint thread; commits checkpoint the WAL \
                     themselves: {e}"
                );
                false
            }
        }
    }

    /// Checkpoint the WAL here, in the commit, once the thread's own pass
    /// is out of the way.
    fn checkpoint_at_commit(&self, wal: &mut Wal, wal_pages: u32) {
        let began = Instant::now();
        let pass = self.checkpoints.lock_pass();
        let waited = began.elapsed();
        self.checkpoints.lock().schedule.began();
        let result = wal.checkpoint_v2(CheckpointMode::PASSIVE);
        drop(pass);
        let took = began.elapsed();
        checkpoint::add_to_totals(took);
        let checkpoint = Checkpoint {
            ran: Ran::AtCommit { waited },
            took,
            wal_pages,
            outcome: checkpoint::outcome(result),
        };
        self.checkpoints.ended(&checkpoint);
        let text = checkpoint.report();
        if checkpoint.is_slow(self.settings.slow) {
            store_log!(Warn, "Slow {text}");
        } else {
            store_log!(Debug, "{text}");
        }
    }
}

impl Drop for Checkpointer {
    /// End the thread and wait for it: it finishes the pass it is on and
    /// closes its connection. Runs as the write connection closes, on
    /// whichever thread closes it, which is never the checkpoint thread.
    fn drop(&mut self) {
        let thread = {
            let mut state = self.checkpoints.lock();
            state.closed = true;
            std::mem::replace(&mut state.thread, Thread::Gone)
        };
        self.checkpoints.wake.notify_all();
        if let Thread::Running(thread) = thread {
            // A panic on the thread was reported where it happened.
            let _ = thread.join();
        }
    }
}

/// Marks the thread gone when it ends for any reason but the connection
/// closing, so commits checkpoint for themselves from then on.
struct ThreadEnds<'a>(&'a Checkpoints);

impl Drop for ThreadEnds<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        if !state.closed {
            // Drops the thread's own handle, which nothing will join.
            state.thread = Thread::Gone;
        }
        #[cfg(test)]
        {
            state.probe.thread_ended = true;
            self.0.changed.notify_all();
        }
    }
}

/// The checkpoint thread: make each pass as it falls due, until the write
/// connection closes.
fn run(checkpoints: &Checkpoints, database: &Path, settings: Settings) {
    thread_qos::set_current(Qos::Utility);
    #[cfg(test)]
    {
        checkpoints.lock().probe.thread_qos = acp_client::current_sched_state().thread_qos;
    }
    // Before the connection, so that it is dropped after it: by the time
    // the thread reads as ended its connection is closed.
    let _ends = ThreadEnds(checkpoints);
    let conn = match open(database, settings.busy_timeout) {
        Ok(conn) => conn,
        Err(e) => {
            log::error!(
                "Couldn't open the store's checkpoint connection; commits checkpoint the WAL \
                 themselves: {e}"
            );
            return;
        }
    };
    #[cfg(test)]
    {
        checkpoints.lock().probe.thread_ready = true;
    }
    while let Some(pass) = checkpoints.next_pass() {
        let held = checkpoints.lock_pass();
        let began = Instant::now();
        let usage = process_usage::baseline(began);
        let cpu = diagnostics::thread::cpu_time();
        let result = conn.wal_checkpoint_v2(Some(rusqlite::MAIN_DB), CheckpointMode::PASSIVE);
        let took = began.elapsed();
        drop(held);
        let checkpoint = Checkpoint {
            ran: Ran::OnThread {
                cpu: cpu
                    .zip(diagnostics::thread::cpu_time())
                    .map(|(before, now)| now.saturating_sub(before)),
                late: pass.late,
            },
            took,
            wal_pages: pass.wal_pages,
            outcome: checkpoint::outcome(result),
        };
        // Nothing is held from here on, so the line can go straight to the
        // logger. A slow one says how the thread and the machine were
        // doing, as a slow lock hold does: no hold reports this time now.
        let slow = checkpoint.is_slow(settings.slow);
        let line = if slow {
            format!(
                "Slow {}, {}",
                checkpoint.report(),
                diagnostics::slow_context(began, usage.as_ref())
            )
        } else {
            checkpoint.report()
        };
        #[cfg(test)]
        checkpoints.lock().probe.lines.push((slow, line.clone()));
        checkpoints.ended(&checkpoint);
        if slow {
            log::warn!("{line}");
        } else {
            log::debug!("{line}");
        }
    }
}

/// The thread's connection to the database at `path`, which must be in
/// WAL mode.
///
/// Read-write, since a checkpoint writes the database file. `synchronous`
/// is set to what the write connection has: either setting syncs at a
/// checkpoint, and this one says so.
fn open(path: &Path, busy_timeout: Duration) -> Result<Connection, String> {
    let open = || -> rusqlite::Result<(Connection, String)> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(busy_timeout)?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        // Reading the mode also has the connection find the WAL: one that
        // has never read the database checkpoints nothing, and reports no
        // error.
        let mode = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        Ok((conn, mode))
    };
    let (conn, mode) = open().map_err(|e| e.to_string())?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(format!("the database is in {mode} mode, not WAL"));
    }
    Ok(conn)
}
