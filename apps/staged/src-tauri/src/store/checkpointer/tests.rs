use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;

use super::*;
use crate::store::deferred_log::capture;
use crate::store::diagnostics::checkpoint::{totals, CheckpointTotals};
use crate::store::timed_lock::TimedMutex;
use crate::store::{MessageRole, Project, RowSlot, RowWrite, Session, Store};

/// How long a test waits for the checkpoint thread to get somewhere.
const THREAD_WAIT: Duration = Duration::from_secs(30);

/// What tests can see of a connection's checkpoints, kept under the state
/// lock.
#[derive(Default)]
pub(super) struct Probe {
    /// Checkpoints the thread has finished.
    thread_passes: u64,
    /// Checkpoints commits have run themselves.
    commit_passes: u64,
    /// Each line the thread logged, and whether it was a warning.
    pub(super) lines: Vec<(bool, String)>,
    /// The thread's QoS class once it had set it.
    pub(super) thread_qos: Option<&'static str>,
    /// The thread has opened its connection.
    pub(super) thread_ready: bool,
    /// The thread has ended and closed its connection.
    pub(super) thread_ended: bool,
    /// The thread makes no pass while this is set: one the OS is not
    /// running.
    pub(super) paused: bool,
}

impl Probe {
    pub(super) fn ended(&mut self, checkpoint: &Checkpoint) {
        match checkpoint.ran {
            Ran::OnThread { .. } => self.thread_passes += 1,
            Ran::AtCommit { .. } => self.commit_passes += 1,
        }
    }
}

impl Checkpoints {
    pub(in crate::store) fn thread_passes(&self) -> u64 {
        self.lock().probe.thread_passes
    }

    pub(in crate::store) fn commit_passes(&self) -> u64 {
        self.lock().probe.commit_passes
    }

    /// Frames in the WAL at the last commit.
    pub(in crate::store) fn wal_frames(&self) -> u32 {
        self.lock().schedule.wal_frames()
    }

    /// How many of them are known to be in the database file.
    pub(in crate::store) fn checkpointed(&self) -> u32 {
        self.lock().schedule.checkpointed()
    }

    pub(in crate::store) fn thread_started(&self) -> bool {
        matches!(self.lock().thread, Thread::Running(_))
    }

    /// Whether commits are left to checkpoint for themselves.
    pub(in crate::store) fn thread_gone(&self) -> bool {
        matches!(self.lock().thread, Thread::Gone)
    }

    pub(in crate::store) fn thread_ended(&self) -> bool {
        self.lock().probe.thread_ended
    }

    pub(in crate::store) fn thread_qos(&self) -> Option<&'static str> {
        self.lock().probe.thread_qos
    }

    fn thread_lines(&self) -> Vec<(bool, String)> {
        self.lock().probe.lines.clone()
    }

    /// Stop the thread making passes, as if the OS were not running it.
    fn pause_thread(&self) {
        self.lock().probe.paused = true;
    }

    fn resume_thread(&self) {
        self.lock().probe.paused = false;
        self.wake.notify_all();
    }

    /// Hold the pass lock, as the thread does for as long as a checkpoint
    /// takes it: a pass in progress that does not end until this is
    /// dropped.
    pub(in crate::store) fn hold_pass(&self) -> MutexGuard<'_, ()> {
        self.lock_pass()
    }

    /// Wait until `done` says so. It is asked again after each checkpoint,
    /// and every few milliseconds for what a commit changes.
    fn wait_until(&self, what: &str, done: impl Fn(&State) -> bool) {
        let deadline = Instant::now() + THREAD_WAIT;
        let mut state = self.lock();
        while !done(&state) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(5))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Wait for the thread to have finished `passes` checkpoints.
    pub(in crate::store) fn wait_for_thread_passes(&self, passes: u64) {
        self.wait_until(&format!("{passes} passes on the thread"), |state| {
            state.probe.thread_passes >= passes
        });
    }

    /// Wait for every frame the last commit left to be in the database
    /// file.
    pub(in crate::store) fn wait_until_checkpointed(&self) {
        self.wait_until("the WAL to be checkpointed", |state| {
            state.schedule.checkpointed() >= state.schedule.wal_frames()
        });
    }

    /// Wait for the thread to have begun the pass it was asked for, which
    /// leaves it holding or waiting for the pass lock.
    fn wait_for_pass_to_begin(&self) {
        self.wait_until("the thread to begin a pass", |state| {
            matches!(state.thread, Thread::Running(_))
                && state.asked_at.is_none()
                && state.schedule.due() != Due::Now
        });
    }

    /// Wait for the thread to have opened its connection. Opening reads
    /// the schema, which makes the thread a reader for that moment.
    fn wait_for_thread_to_be_ready(&self) {
        self.wait_until("the thread to open its connection", |state| {
            state.probe.thread_ready
        });
    }

    fn wait_for_thread_to_end(&self) {
        self.wait_until("the thread to end", |state| state.probe.thread_ended);
    }
}

/// A pass at 8 pages and a checkpoint at commit at 64, so a test writes
/// kilobytes to get to either.
const PASS: u32 = 8;
const COMMIT: u32 = 64;

/// A follow-up that never comes within a test.
const NO_FOLLOW_UP: Duration = Duration::from_secs(3600);

fn settings(follow_up: Duration) -> Settings {
    Settings {
        limits: Limits {
            pass_frames: PASS,
            commit_frames: COMMIT,
            follow_up,
        },
        // Whether a checkpoint counts as slow is each test's to say.
        slow: Duration::from_secs(3600),
        busy_timeout: Duration::from_secs(5),
    }
}

/// A WAL database with one table, and its write connection.
struct Db {
    dir: tempfile::TempDir,
    conn: Connection,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("checkpoint.db")).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, body BLOB)")
            .unwrap();
        Self { dir, conn }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("checkpoint.db")
    }

    /// Checkpoint on a thread, as the store does.
    fn with_thread(mut self, settings: Settings) -> (Self, Arc<Checkpoints>) {
        let database = self.path();
        let checkpoints = install(&mut self.conn, Some(database), settings).unwrap();
        (self, checkpoints)
    }

    /// Checkpoint with no thread to hand it to.
    fn without_thread(mut self, settings: Settings) -> (Self, Arc<Checkpoints>) {
        let checkpoints = install(&mut self.conn, None, settings).unwrap();
        (self, checkpoints)
    }

    fn wal_path(&self) -> PathBuf {
        self.dir.path().join("checkpoint.db-wal")
    }

    /// The WAL file's size, which only grows until the WAL is removed: the
    /// most the WAL has held.
    fn wal_bytes(&self) -> u64 {
        std::fs::metadata(self.wal_path()).map_or(0, |meta| meta.len())
    }

    /// A read-only connection of its own, as a store reader is.
    fn reader(&self) -> Connection {
        reader_of(&self.path())
    }
}

fn reader_of(database: &Path) -> Connection {
    Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

/// Commit a row that takes `pages` pages of WAL, and a page or two more.
fn write_pages(conn: &Connection, pages: u32) {
    conn.execute(
        "INSERT INTO t (body) VALUES (zeroblob(?1))",
        [i64::from(pages) * 4096],
    )
    .unwrap();
}

/// One small row: a page or two of WAL.
fn write_a_little(conn: &Connection) {
    conn.execute("INSERT INTO t (body) VALUES (zeroblob(100))", [])
        .unwrap();
}

fn rows(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM t", [], |row| row.get(0))
        .unwrap()
}

/// The size of a WAL file holding `frames` pages.
fn wal_bytes_for(frames: u32) -> u64 {
    32 + u64::from(frames) * (4096 + 24)
}

// =============================================================================
// On the thread
// =============================================================================

/// The commit that takes the WAL past the limit returns without running a
/// checkpoint. The thread runs it, and the next commit starts the WAL
/// again.
#[test]
fn a_commit_past_the_limit_is_checkpointed_by_the_thread_and_not_in_the_commit() {
    let (db, checkpoints) = Db::new().with_thread(settings(NO_FOLLOW_UP));
    let before = totals();

    // Under the limit there is nothing to checkpoint, and no thread yet.
    write_a_little(&db.conn);
    assert!(!checkpoints.thread_started());

    write_pages(&db.conn, 40);
    assert_eq!(
        totals().since(&before),
        CheckpointTotals::default(),
        "the commit ran no checkpoint"
    );
    checkpoints.wait_until_checkpointed();
    assert!(checkpoints.thread_started());
    assert_eq!(checkpoints.thread_passes(), 1);
    assert_eq!(checkpoints.commit_passes(), 0);
    assert!(checkpoints.checkpointed() >= 40);

    let lines = checkpoints.thread_lines();
    let [(slow, line)] = lines.as_slice() else {
        panic!("one line for the one checkpoint: {lines:?}");
    };
    assert!(!slow, "{line}");
    assert!(line.starts_with("store checkpoint: "), "{line}");
    assert!(line.contains(" frames checkpointed"), "{line}");

    // Every frame is in the database file, so the next commit starts the
    // WAL again from its first frame instead of growing it.
    let grown = db.wal_bytes();
    write_a_little(&db.conn);
    assert_eq!(db.wal_bytes(), grown, "the WAL was reused, not extended");
    assert!(checkpoints.wal_frames() < PASS);
    // And the thread has nothing more to do.
    assert_eq!(checkpoints.thread_passes(), 1);
    assert_eq!(totals().since(&before), CheckpointTotals::default());
}

/// A pass that is taking a long time (a sync on a busy disk) holds up no
/// commit: writes go on, the WAL takes them, and none of them checkpoints.
#[test]
fn commits_do_not_wait_for_a_pass_in_progress() {
    let (db, checkpoints) = Db::new().with_thread(settings(NO_FOLLOW_UP));
    let in_progress = checkpoints.hold_pass();

    // On a thread of their own, so that a commit that did wait fails the
    // test and does not hang it.
    let (done, finished) = mpsc::channel();
    let committing = Arc::clone(&checkpoints);
    std::thread::spawn(move || {
        let before = totals();
        // Past the limit: the thread is asked, and is stuck in its pass.
        write_pages(&db.conn, 20);
        committing.wait_for_pass_to_begin();
        // More, to just under the backstop.
        write_pages(&db.conn, 10);
        write_pages(&db.conn, 10);
        write_pages(&db.conn, 10);
        let _ = done.send((totals().since(&before), db));
    });
    let (ran, db) = finished
        .recv_timeout(THREAD_WAIT)
        .expect("the commits returned with the pass still in progress");
    // Moved to after `db`, so that a failed assertion lets go of the pass
    // before it closes the connection, which waits for the thread.
    let in_progress = in_progress;
    assert_eq!(
        ran,
        CheckpointTotals::default(),
        "and none of them ran a checkpoint"
    );
    assert!(checkpoints.wal_frames() < COMMIT);
    assert_eq!(checkpoints.thread_passes(), 0);
    assert_eq!(checkpoints.commit_passes(), 0);
    assert_eq!(rows(&db.conn), 4);

    // The pass ends, and the thread comes back for what was committed
    // during it once there is a limit's worth.
    drop(in_progress);
    checkpoints.wait_until_checkpointed();
    assert_eq!(checkpoints.commit_passes(), 0);
}

/// Frames a pass could not copy are copied by a follow-up pass, with no
/// commit to ask for it: a writer that has paused is left with a WAL its
/// next commit can start again. Here a read holds the first pass back; the
/// same follow-up picks up frames committed while a pass ran.
#[test]
fn what_a_pass_left_is_copied_by_a_follow_up_with_no_commit_to_ask_for_it() {
    let (db, checkpoints) = Db::new().with_thread(settings(Duration::from_millis(20)));
    let reader = db.reader();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(rows(&reader), 0);
    write_pages(&db.conn, 20);
    checkpoints.wait_for_thread_passes(1);
    assert!(checkpoints.checkpointed() < checkpoints.wal_frames());

    reader.execute_batch("COMMIT").unwrap();
    checkpoints.wait_until_checkpointed();
    assert_eq!(checkpoints.commit_passes(), 0);
    let grown = db.wal_bytes();
    write_a_little(&db.conn);
    assert_eq!(db.wal_bytes(), grown, "the WAL started again");

    // With nothing left the thread stops coming back.
    let passes = checkpoints.thread_passes();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(checkpoints.thread_passes(), passes);
}

/// A slow checkpoint on the thread is a warning with the thread and the
/// machine in it, as a slow lock hold has: no hold reports this time now.
#[test]
fn a_slow_checkpoint_on_the_thread_is_a_warning_that_names_the_thread() {
    let (db, checkpoints) = Db::new().with_thread(Settings {
        // Every checkpoint is slow.
        slow: Duration::ZERO,
        ..settings(NO_FOLLOW_UP)
    });
    write_pages(&db.conn, 40);
    checkpoints.wait_for_thread_passes(1);
    let lines = checkpoints.thread_lines();
    let [(slow, line)] = lines.as_slice() else {
        panic!("one line for the one checkpoint: {lines:?}");
    };
    assert!(slow, "{line}");
    assert!(line.starts_with("Slow store checkpoint: "), "{line}");
    assert!(
        line.contains(" frames checkpointed")
            && line.contains(", on thread store-checkpoint (ThreadId("),
        "{line}"
    );
    #[cfg(unix)]
    assert!(line.contains("s on CPU) with the WAL at "), "{line}");
}

#[cfg(target_os = "macos")]
#[test]
fn the_checkpoint_thread_runs_at_utility_qos() {
    let (db, checkpoints) = Db::new().with_thread(settings(NO_FOLLOW_UP));
    write_pages(&db.conn, 40);
    checkpoints.wait_for_thread_passes(1);
    assert_eq!(checkpoints.thread_qos(), Some("utility"));
    // The slow report's scheduling snapshot is what shows it in a log.
    assert_eq!(Qos::Utility.name(), "utility");
}

// =============================================================================
// The WAL stays bounded
// =============================================================================

/// A thread the OS never runs checkpoints nothing. The WAL still stops at
/// the backstop: the commit that reaches it checkpoints, and the next one
/// starts the WAL again.
#[test]
fn the_wal_stays_under_the_backstop_with_a_thread_that_never_runs() {
    let (db, checkpoints) = Db::new().with_thread(settings(NO_FOLLOW_UP));
    checkpoints.pause_thread();
    let before = totals();
    // The first commit past the limit starts the thread, which gets as far
    // as opening its connection.
    write_pages(&db.conn, 10);
    checkpoints.wait_for_thread_to_be_ready();
    for _ in 1..200 {
        write_pages(&db.conn, 10);
    }
    assert_eq!(rows(&db.conn), 200);
    assert_eq!(checkpoints.thread_passes(), 0);
    let at_commit = totals().since(&before);
    assert!(
        at_commit.count >= 10,
        "commits checkpointed for themselves: {at_commit:?}"
    );
    assert_eq!(checkpoints.commit_passes(), at_commit.count);
    // 2,000 pages and more were written. With no read in progress to keep
    // a commit from starting the WAL again, it never held more than the
    // backstop and the commit that reached it (10 pages of row and a few
    // of table).
    let most = wal_bytes_for(COMMIT + 16);
    assert!(
        db.wal_bytes() <= most,
        "the WAL reached {} bytes, over {most}",
        db.wal_bytes()
    );

    // The thread takes over again once it runs.
    checkpoints.resume_thread();
    write_pages(&db.conn, 10);
    checkpoints.wait_for_thread_passes(1);
}

/// The commit that reaches the backstop while the thread is in a pass
/// waits for that pass, then checkpoints with the writer stopped, so
/// nothing is left and the WAL starts again. The log says the thread fell
/// behind, and the commit's line says what it waited for.
#[test]
fn a_commit_at_the_backstop_waits_for_the_pass_in_progress_then_checkpoints() {
    let (db, checkpoints) = Db::new().with_thread(Settings {
        slow: Duration::ZERO,
        ..settings(NO_FOLLOW_UP)
    });
    let (at_backstop, reached) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    // The connection comes back on a channel of its own, made before the
    // pass is held: a failed assertion then lets go of the pass before it
    // drops the connection, whose close waits for the thread, which is
    // waiting for the pass.
    let (give_back, given_back) = mpsc::channel();
    let in_progress = checkpoints.hold_pass();
    let committing = Arc::clone(&checkpoints);
    std::thread::spawn(move || {
        let written: Rc<RefCell<Vec<(log::Level, String)>>> = Rc::default();
        let _capturing = capture::lines({
            let written = Rc::clone(&written);
            move |level, line| written.borrow_mut().push((level, line.to_string()))
        });
        let before = totals();
        write_pages(&db.conn, 20);
        committing.wait_for_pass_to_begin();
        write_pages(&db.conn, 30);
        assert!(committing.wal_frames() < COMMIT);
        let _ = at_backstop.send(());
        // This one takes the WAL past the backstop.
        write_pages(&db.conn, 20);
        let written = written.borrow().clone();
        let _ = done.send((totals().since(&before), written));
        let _ = give_back.send(db);
    });
    reached.recv_timeout(THREAD_WAIT).unwrap();
    assert!(
        finished.recv_timeout(Duration::from_millis(200)).is_err(),
        "the commit at the backstop waits for the pass in progress"
    );
    drop(in_progress);
    let (ran, written) = finished.recv_timeout(THREAD_WAIT).unwrap();
    let db = given_back.recv_timeout(THREAD_WAIT).unwrap();

    assert_eq!(ran.count, 1, "one commit checkpointed: {ran:?}");
    assert!(
        ran.time >= Duration::from_millis(100),
        "its wait is part of what the checkpoint cost the commit: {ran:?}"
    );
    let [(behind_level, behind), (level, line)] = written.as_slice() else {
        panic!("a line for falling behind and one for the checkpoint: {written:?}");
    };
    assert_eq!(*behind_level, log::Level::Warn);
    assert!(
        behind.starts_with("The store's WAL is at ")
            && behind.ends_with(
                ": the checkpoint thread has not kept it under 64, so commits checkpoint it \
                 themselves until it starts again"
            ),
        "{behind}"
    );
    assert_eq!(*level, log::Level::Warn);
    assert!(
        line.starts_with("Slow store checkpoint at commit: ")
            && line.contains("s of it waiting for the checkpoint thread's pass) with the WAL at ")
            && line.ends_with(" frames checkpointed"),
        "{line}"
    );

    // With the writer stopped the checkpoint copied every frame, whatever
    // the thread's own pass got to.
    checkpoints.wait_until_checkpointed();
    let grown = db.wal_bytes();
    write_a_little(&db.conn);
    assert_eq!(db.wal_bytes(), grown, "the WAL started again");
    assert!(grown <= wal_bytes_for(COMMIT + 26), "{grown}");
}

/// A writer that never pauses, with the thread running: its passes never
/// find the WAL finished, since there is always a commit after the frames
/// they copied. The backstop is what starts the WAL again.
#[test]
fn the_wal_stays_bounded_under_a_writer_that_never_pauses() {
    let (db, checkpoints) = Db::new().with_thread(settings(Duration::from_millis(1)));
    for _ in 0..400 {
        write_pages(&db.conn, 6);
    }
    assert_eq!(rows(&db.conn), 400);
    assert!(checkpoints.thread_passes() > 0);
    // 2,400 pages and more were written. The WAL can pass the backstop by
    // more than one commit only when the write after a commit's checkpoint
    // meets the thread at the WAL's locks and appends instead of starting
    // again; a few commits of room covers that many times over.
    let most = wal_bytes_for(COMMIT + 8 * 10);
    assert!(
        db.wal_bytes() <= most,
        "the WAL reached {} bytes, over {most}",
        db.wal_bytes()
    );
}

/// A read in progress pins the WAL: no checkpoint can copy what it has
/// not seen. The thread comes back for the rest at intervals and not in a
/// loop, commits keep landing, the backstop's checkpoints copy nothing
/// more either, and once the read ends the WAL is checkpointed and starts
/// again.
#[test]
fn a_reader_holds_checkpoints_back_and_the_wal_starts_again_once_it_ends() {
    let follow_up = Duration::from_millis(20);
    let (db, checkpoints) = Db::new().with_thread(settings(follow_up));
    write_a_little(&db.conn);
    let reader = db.reader();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(rows(&reader), 1);

    write_pages(&db.conn, 40);
    checkpoints.wait_for_thread_passes(2);
    assert!(
        checkpoints.checkpointed() < 40,
        "the reader's snapshot holds the checkpoint back: {} frames copied",
        checkpoints.checkpointed()
    );
    // It retries after each wait, and no more often.
    let (began, passes) = (Instant::now(), checkpoints.thread_passes());
    checkpoints.wait_for_thread_passes(passes + 2);
    std::thread::sleep(Duration::from_millis(100));
    let retries = checkpoints.thread_passes() - passes;
    let at_most = began.elapsed().as_millis() / follow_up.as_millis() + 2;
    assert!(
        u128::from(retries) <= at_most,
        "{retries} retries in {:?}",
        began.elapsed()
    );
    assert_eq!(checkpoints.commit_passes(), 0);

    // Past the backstop commits checkpoint too, and still land.
    for _ in 0..6 {
        write_pages(&db.conn, 10);
    }
    assert!(checkpoints.wal_frames() >= COMMIT);
    assert!(checkpoints.commit_passes() > 0);
    assert!(checkpoints.checkpointed() < 40);
    assert_eq!(rows(&db.conn), 8);
    // The reader still sees what it began with.
    assert_eq!(rows(&reader), 1);

    // The read ends. The thread's next retry copies everything, with no
    // commit to ask for it.
    reader.execute_batch("COMMIT").unwrap();
    checkpoints.wait_until_checkpointed();
    // And the WAL starts again within a commit or two: the first may find
    // the thread at the WAL's locks.
    let grown = db.wal_bytes();
    for _ in 0..3 {
        write_a_little(&db.conn);
    }
    assert!(
        checkpoints.wal_frames() < PASS,
        "{} frames",
        checkpoints.wal_frames()
    );
    assert_eq!(db.wal_bytes(), grown, "the WAL was reused, not extended");
}

/// Writers, readers and the checkpoint thread all at once: every commit
/// lands, no statement fails on a lock, and a reader's snapshot never
/// goes backwards.
#[test]
fn commits_and_reads_go_on_while_the_thread_checkpoints() {
    let (db, checkpoints) = Db::new().with_thread(settings(Duration::from_millis(1)));
    let stop = std::sync::atomic::AtomicBool::new(false);
    let database = db.path();
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3)
            .map(|_| {
                scope.spawn(|| {
                    let reader = reader_of(&database);
                    let mut seen = 0;
                    let mut reads = 0;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        reader.execute_batch("BEGIN").unwrap();
                        let now = rows(&reader);
                        assert_eq!(rows(&reader), now, "one snapshot per transaction");
                        reader.execute_batch("COMMIT").unwrap();
                        assert!(now >= seen, "{now} rows after {seen}");
                        seen = now;
                        reads += 1;
                    }
                    reads
                })
            })
            .collect();
        for round in 0..300 {
            write_pages(&db.conn, 1 + round % 12);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for reader in readers {
            assert!(reader.join().unwrap() > 0);
        }
    });
    assert_eq!(rows(&db.conn), 300);
    assert!(checkpoints.thread_passes() > 0);
    // With the readers gone the WAL is checkpointed and starts again.
    write_pages(&db.conn, 10);
    checkpoints.wait_until_checkpointed();
    for _ in 0..3 {
        write_a_little(&db.conn);
    }
    assert!(checkpoints.wal_frames() < PASS);
    let integrity: String = db
        .conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

// =============================================================================
// Shutdown
// =============================================================================

/// Closing the write connection ends the thread: by the time the close
/// returns the thread has closed its connection, and the write connection,
/// the database's last, has removed the WAL.
#[test]
fn closing_the_write_connection_ends_the_thread() {
    let (db, checkpoints) = Db::new().with_thread(settings(NO_FOLLOW_UP));
    write_pages(&db.conn, 40);
    checkpoints.wait_for_thread_passes(1);
    assert!(db.wal_path().exists());
    assert!(!checkpoints.thread_ended());

    let Db { dir, conn } = db;
    drop(conn);
    assert!(checkpoints.thread_ended());
    assert!(checkpoints.thread_gone());
    assert!(
        !dir.path().join("checkpoint.db-wal").exists(),
        "no connection is left to keep the WAL"
    );
    // What was committed is in the database file.
    let reopened = Connection::open(dir.path().join("checkpoint.db")).unwrap();
    assert_eq!(rows(&reopened), 1);
}

/// A thread waiting out the time to its next pass ends at once.
#[test]
fn closing_ends_a_thread_that_is_waiting_for_a_follow_up() {
    let (db, checkpoints) = Db::new().with_thread(settings(NO_FOLLOW_UP));
    let reader = db.reader();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(rows(&reader), 0);
    write_pages(&db.conn, 20);
    // The read left frames behind, and their follow-up is an hour away.
    checkpoints.wait_for_thread_passes(1);
    assert!(checkpoints.checkpointed() < checkpoints.wal_frames());

    let closed = Instant::now();
    drop(db);
    assert!(checkpoints.thread_ended());
    assert!(closed.elapsed() < THREAD_WAIT);
    assert_eq!(checkpoints.thread_passes(), 1);
}

/// And so does one parked with nothing due.
#[test]
fn closing_ends_a_thread_that_has_nothing_to_do() {
    let (db, checkpoints) = Db::new().with_thread(settings(NO_FOLLOW_UP));
    write_pages(&db.conn, 20);
    checkpoints.wait_until_checkpointed();
    drop(db);
    assert!(checkpoints.thread_ended());
}

/// A connection that never reached the limit never started a thread, and
/// closes with nothing to wait for.
#[test]
fn closing_a_connection_that_never_checkpointed_has_no_thread_to_end() {
    let (db, checkpoints) = Db::new().with_thread(settings(NO_FOLLOW_UP));
    write_a_little(&db.conn);
    drop(db);
    assert!(!checkpoints.thread_ended());
    assert!(checkpoints.thread_gone());
    assert_eq!(checkpoints.thread_passes(), 0);
}

/// A pass in progress when the connection closes is finished, not
/// abandoned: the close waits for it.
#[test]
fn closing_waits_for_the_pass_in_progress() {
    let (db, checkpoints) = Db::new().with_thread(settings(NO_FOLLOW_UP));
    let in_progress = checkpoints.hold_pass();

    // The commit and the close are on a thread of their own, so that a
    // commit that waited for the pass fails the test and does not hang it.
    let (committed, was_committed) = mpsc::channel();
    let (close, closing) = mpsc::channel::<()>();
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        write_pages(&db.conn, 40);
        let _ = committed.send(());
        let _ = closing.recv();
        drop(db);
        let _ = done.send(());
    });
    was_committed
        .recv_timeout(THREAD_WAIT)
        .expect("the commit returned with the pass still in progress");
    checkpoints.wait_for_pass_to_begin();
    close.send(()).unwrap();
    assert!(
        finished.recv_timeout(Duration::from_millis(200)).is_err(),
        "the close waits for the pass"
    );
    assert!(!checkpoints.thread_ended());
    drop(in_progress);
    finished.recv_timeout(THREAD_WAIT).unwrap();
    assert!(checkpoints.thread_ended());
    assert_eq!(checkpoints.thread_passes(), 1, "the pass ran to its end");
}

// =============================================================================
// No thread
// =============================================================================

/// With no thread the hook stands in for SQLite's automatic checkpoint:
/// commits past the limit are checkpointed and counted on the committing
/// thread, and commits under it are not.
#[test]
fn with_no_thread_commits_past_the_limit_checkpoint_and_are_counted() {
    let (db, checkpoints) = Db::new().without_thread(settings(NO_FOLLOW_UP));
    let before = totals();

    write_a_little(&db.conn);
    assert_eq!(totals().since(&before).count, 0);

    write_pages(&db.conn, 40);
    assert_eq!(totals().since(&before).count, 1);
    assert_eq!(checkpoints.commit_passes(), 1);

    let grown = db.wal_bytes();
    write_a_little(&db.conn);
    assert_eq!(db.wal_bytes(), grown, "the WAL was reused, not extended");
    assert_eq!(totals().since(&before).count, 1);

    assert!(!checkpoints.thread_started());
    assert_eq!(checkpoints.thread_passes(), 0);
    // Another thread's totals are its own.
    let elsewhere = std::thread::spawn(totals).join().unwrap();
    assert_eq!(elsewhere, CheckpointTotals::default());
}

/// Without the hook's checkpoints or SQLite's own, nothing checkpoints:
/// the tests above would pass vacuously if commits were checkpointed some
/// other way.
#[test]
fn a_limit_never_reached_never_checkpoints() {
    let (db, checkpoints) = Db::new().without_thread(Settings {
        limits: Limits {
            pass_frames: u32::MAX,
            commit_frames: u32::MAX,
            follow_up: NO_FOLLOW_UP,
        },
        ..settings(NO_FOLLOW_UP)
    });
    let before = totals();
    write_pages(&db.conn, 40);
    let grown = db.wal_bytes();
    write_pages(&db.conn, 40);
    assert!(db.wal_bytes() > grown, "the WAL kept growing");
    assert_eq!(totals().since(&before).count, 0);
    assert_eq!(checkpoints.commit_passes(), 0);
}

/// A thread that cannot open its connection ends, and commits checkpoint
/// at the limit from then on.
#[test]
fn a_thread_that_cannot_open_its_connection_leaves_checkpoints_to_commits() {
    let mut db = Db::new();
    let missing = db.dir.path().join("missing").join("checkpoint.db");
    let checkpoints = install(&mut db.conn, Some(missing), settings(NO_FOLLOW_UP)).unwrap();
    let before = totals();

    // The first commit past the limit starts the thread and leaves the
    // checkpoint to it.
    write_pages(&db.conn, 20);
    assert_eq!(totals().since(&before).count, 0);
    checkpoints.wait_for_thread_to_end();
    assert!(checkpoints.thread_gone());
    assert_eq!(checkpoints.thread_passes(), 0);

    // The next one checkpoints for itself, and the WAL starts again.
    write_pages(&db.conn, 20);
    assert_eq!(totals().since(&before).count, 1);
    let grown = db.wal_bytes();
    write_a_little(&db.conn);
    assert_eq!(db.wal_bytes(), grown, "the WAL was reused, not extended");
}

/// A checkpoint at commit is made with the write connection held, and its
/// line is written only after the connection is released: a logger that
/// blocks must not block the store's writes with it.
#[test]
fn a_checkpoint_at_commit_is_reported_after_the_connection_is_released() {
    let (db, _checkpoints) = Db::new().without_thread(Settings {
        // Every checkpoint is slow.
        slow: Duration::ZERO,
        ..settings(NO_FOLLOW_UP)
    });
    let Db { dir: _dir, conn } = db;
    let lock = Arc::new(TimedMutex::new(conn, "the write connection"));

    // Each line the logger is given, and whether the connection was free
    // to take at that moment.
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
    write_pages(&conn, 40);
    assert_eq!(totals().since(&before).count, 1, "the commit checkpointed");
    assert!(
        written.borrow().is_empty(),
        "nothing is logged while the connection is held: {:?}",
        written.borrow()
    );
    // The hold says what the checkpoint cost it.
    let report = conn.report_if_slower_than(Duration::ZERO).unwrap();
    assert!(report.contains(" in 1 checkpoint)"), "{report}");

    drop(conn);
    let written = written.borrow();
    assert!(
        written.iter().all(|(_, _, free)| *free),
        "the connection was released before anything was written: {written:?}"
    );
    // On a loaded machine the hold itself can be slow and say so too.
    let checkpoints: Vec<_> = written
        .iter()
        .filter(|(_, line, _)| line.contains("store checkpoint at commit: "))
        .collect();
    let [(level, line, _)] = checkpoints.as_slice() else {
        panic!("one line for the one checkpoint: {written:?}");
    };
    assert_eq!(*level, log::Level::Warn);
    assert!(
        line.starts_with("Slow store checkpoint at commit: "),
        "{line}"
    );
    assert!(line.ends_with(" frames checkpointed"), "{line}");
}

// =============================================================================
// In a store
// =============================================================================

fn store_with_session() -> (Store, String) {
    let store = Store::in_memory().unwrap();
    let project = Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let session = Session::new_running("prompt", std::path::Path::new("/tmp"));
    store.create_session(&session).unwrap();
    (store, session.id)
}

fn message(session_id: &str, megabytes: usize) -> RowWrite {
    RowWrite {
        slot: RowSlot::new(),
        session_id: session_id.to_string(),
        role: MessageRole::Assistant,
        content: "x".repeat(megabytes * 1024 * 1024),
        on_insert: None,
    }
}

/// The store's own limit, through the store's own write connection: a
/// write that takes the WAL past 1,000 pages holds the connection for no
/// checkpoint, and the thread checkpoints after it.
#[test]
fn a_store_write_past_the_limit_holds_the_connection_for_no_checkpoint() {
    let store = Store::in_memory().unwrap();
    let checkpoints = Arc::clone(&store.checkpoints);
    assert!(
        !checkpoints.thread_started(),
        "no thread until it is needed"
    );

    let conn = store.hold_connection();
    conn.execute_batch("CREATE TABLE checkpoint_test (body BLOB)")
        .unwrap();
    // 1,200 pages and more.
    conn.execute(
        "INSERT INTO checkpoint_test (body) VALUES (zeroblob(5000000))",
        [],
    )
    .unwrap();
    let report = conn.report_if_slower_than(Duration::ZERO).unwrap();
    assert!(!report.contains("checkpoint"), "{report}");
    drop(conn);

    checkpoints.wait_until_checkpointed();
    assert!(checkpoints.checkpointed() >= 1200);
    assert_eq!(checkpoints.thread_passes(), 1);
    assert_eq!(checkpoints.commit_passes(), 0);
    #[cfg(target_os = "macos")]
    assert_eq!(checkpoints.thread_qos(), Some("utility"));
}

/// The writer thread's queued writes land while a pass is in progress:
/// the stall this change removes.
#[test]
fn queued_writes_land_while_a_pass_is_in_progress() {
    let (store, session_id) = store_with_session();
    let in_progress = store.checkpoints.hold_pass();
    // 1,500 pages and more between them: past the limit, short of the
    // backstop.
    for _ in 0..3 {
        store.queue_row_write(message(&session_id, 2));
    }
    assert!(
        store.flush_writes_blocking(THREAD_WAIT),
        "the writes were stored with the pass still in progress"
    );
    assert_eq!(store.get_session_messages(&session_id).unwrap().len(), 3);
    assert!(store.checkpoints.wal_frames() >= 1000);
    assert_eq!(store.checkpoints.thread_passes(), 0);
    assert_eq!(store.checkpoints.commit_passes(), 0);

    drop(in_progress);
    store.checkpoints.wait_for_thread_passes(1);
}

/// Dropping the store ends its checkpoint thread, whichever thread ends
/// up closing the write connection (here the writer thread's view of the
/// store is the last to let go of it).
#[test]
fn dropping_the_store_ends_its_checkpoint_thread() {
    let (store, session_id) = store_with_session();
    let checkpoints = Arc::clone(&store.checkpoints);
    for _ in 0..3 {
        store.queue_row_write(message(&session_id, 2));
    }
    assert!(store.flush_writes_blocking(THREAD_WAIT));
    checkpoints.wait_for_thread_passes(1);
    assert!(!checkpoints.thread_ended());

    drop(store);
    assert!(checkpoints.thread_ended());
}

/// A database with no WAL has nothing to checkpoint and no file for a
/// second connection: no thread, and writes work as they did.
#[test]
fn a_store_with_no_wal_has_no_checkpoint_thread() {
    let store = Store::new(":memory:").unwrap();
    assert!(store.checkpoints.thread_gone());
    let conn = store.hold_connection();
    conn.execute_batch("CREATE TABLE checkpoint_test (body BLOB)")
        .unwrap();
    conn.execute(
        "INSERT INTO checkpoint_test (body) VALUES (zeroblob(5000000))",
        [],
    )
    .unwrap();
    drop(conn);
    assert!(!store.checkpoints.thread_started());
    assert_eq!(store.checkpoints.thread_passes(), 0);
    assert_eq!(store.checkpoints.commit_passes(), 0);
}
