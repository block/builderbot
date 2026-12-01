//! The background lane against a real reader pool (see [`super::read_lane`]).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::connections::{PooledReader, ReadPool, READERS};
use super::read_lane::{background_reads, ReadLane, RESERVED_FOR_FOREGROUND};
use super::{Project, Store};

/// Long enough for any machine to run one query, short enough that a
/// regression fails the test instead of hanging it.
const PATIENCE: Duration = Duration::from_secs(20);

/// Long enough for a read that is free to run to have run.
const SETTLE: Duration = Duration::from_millis(150);

/// How many readers background reads may hold in a test store.
const LANE: usize = READERS - RESERVED_FOR_FOREGROUND;

/// Fill the background lane: as many readers as it allows, held as slow
/// background reads would hold them.
fn fill_lane(store: &Store) -> Vec<PooledReader<'_>> {
    (0..LANE)
        .map(|_| {
            store
                .readers
                .checkout_in(ReadLane::Background)
                .expect("the pool has readers")
        })
        .collect()
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The freeze this is for: with every background read stuck, a command's
/// read still finds a reader, and so do as many as were kept back.
#[test]
fn a_full_background_lane_leaves_readers_for_foreground_reads() {
    let store = Store::in_memory().unwrap();
    store.create_project(&Project::new("owner/repo")).unwrap();
    let stuck = fill_lane(&store);

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let store = &store;
        scope.spawn(move || {
            // Each is held while the next is taken, as overlapping commands.
            let held: Vec<_> = (0..RESERVED_FOR_FOREGROUND)
                .map(|_| store.read_conn())
                .collect();
            let _ = tx.send(held.len());
        });
        assert_eq!(
            rx.recv_timeout(PATIENCE),
            Ok(RESERVED_FOR_FOREGROUND),
            "foreground reads waited behind the background lane"
        );
    });
    assert_eq!(store.list_projects().unwrap().len(), 1);
    drop(stuck);
}

/// A background read with its lane full waits for a background read to
/// finish. Free readers do not let it in, and neither does a foreground
/// read finishing.
#[test]
fn a_background_read_waits_for_its_lane_not_for_a_free_reader() {
    let store = Store::in_memory().unwrap();
    let mut stuck = fill_lane(&store);
    let foreground = store.readers.checkout().expect("the pool has readers");

    std::thread::scope(|scope| {
        let read = scope.spawn(|| background_reads(|| store.list_projects().map(|p| p.len())));
        std::thread::sleep(SETTLE);
        assert!(
            !read.is_finished(),
            "a background read took a reader kept for the foreground"
        );
        drop(foreground);
        std::thread::sleep(SETTLE);
        assert!(
            !read.is_finished(),
            "a foreground read finishing made room in the background lane"
        );
        drop(stuck.pop());
        wait_until("the background read to get the place given up", || {
            read.is_finished()
        });
        assert_eq!(read.join().unwrap().unwrap(), 0);
    });
    drop(stuck);
}

/// The lane only limits background reads: a foreground read can take
/// every reader, and then a background read with room in its lane waits
/// for a reader like any other read.
#[test]
fn the_foreground_can_take_every_reader() {
    let store = Store::in_memory().unwrap();
    let mut held = store.hold_readers();
    assert_eq!(held.len(), READERS);

    std::thread::scope(|scope| {
        let read = scope.spawn(|| background_reads(|| store.list_projects().map(|p| p.len())));
        std::thread::sleep(SETTLE);
        assert!(!read.is_finished(), "the read ran with every reader busy");
        drop(held.pop());
        wait_until("the background read to get the released reader", || {
            read.is_finished()
        });
        assert_eq!(read.join().unwrap().unwrap(), 0);
    });
}

/// More background reads than the lane holds: each place given up lets
/// one in, and none is left waiting.
#[test]
fn every_waiting_background_read_is_served() {
    let store = Store::in_memory().unwrap();
    let stuck = fill_lane(&store);
    std::thread::scope(|scope| {
        let reads: Vec<_> = (0..LANE * 3)
            .map(|_| scope.spawn(|| background_reads(|| store.list_projects().map(|p| p.len()))))
            .collect();
        std::thread::sleep(SETTLE);
        assert!(reads.iter().all(|read| !read.is_finished()));
        drop(stuck);
        wait_until("every background read to finish", || {
            reads.iter().all(|read| read.is_finished())
        });
        for read in reads {
            assert_eq!(read.join().unwrap().unwrap(), 0);
        }
    });
}

/// A slow wait for the lane is reported as that, with the background reads
/// that held it, and not as a wait for a reader: readers were free.
#[test]
fn a_slow_wait_for_the_lane_reports_the_background_reads_that_held_it() {
    let store = Store::in_memory().unwrap();
    let waited_for = Duration::from_millis(150);
    let mut stuck = fill_lane(&store);

    let report = std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            let reader = store
                .readers
                .checkout_in(ReadLane::Background)
                .expect("the pool has readers");
            reader.report_if_slower_than(waited_for)
        });
        std::thread::sleep(waited_for * 2);
        assert!(!read.is_finished(), "the read ran with its lane full");
        drop(stuck.pop());
        read.join().unwrap()
    })
    .expect("a wait past the threshold is reported");
    drop(stuck);

    let here = file!();
    let (before, after) = report
        .split_once(" for a background store reader (held by ")
        .unwrap_or_else(|| panic!("not a wait for the lane: {report}"));
    assert!(
        before.starts_with("Slow store lock on store reader ")
            && before.contains(&format!(" at {here}:")),
        "{report}"
    );
    let (holders, _) = after
        .split_once(" when the wait began), held ")
        .unwrap_or_else(|| panic!("no holders: {report}"));
    // `fill_lane` checks every place out from one line of this file.
    assert!(
        holders.starts_with(&format!("{here}:")) && !holders.contains(", "),
        "one holding call site, in this file: {report}"
    );
}

/// A background read that waits a long time for its lane says so while it
/// waits, naming the background reads that hold the lane then.
#[test]
fn a_long_wait_for_the_lane_is_reported_while_it_lasts() {
    let store = Store::in_memory().unwrap();
    let path = store.temp_dir.as_ref().unwrap().path().join("staged.db");
    let pool = ReadPool::open(&path, RESERVED_FOR_FOREGROUND + 1)
        .reporting_waits_every(Duration::from_millis(50));

    let stuck = pool
        .checkout_in(ReadLane::Background)
        .expect("the pool has readers");
    assert!(pool.still_waiting_reports().is_empty());

    std::thread::scope(|scope| {
        let read = scope.spawn(|| drop(pool.checkout_in(ReadLane::Background)));
        wait_until("the wait to be reported twice", || {
            pool.still_waiting_reports().len() >= 2
        });
        assert!(!read.is_finished(), "the read ran with its lane full");
        drop(stuck);
        read.join().unwrap();
    });

    let here = file!();
    for report in pool.still_waiting_reports() {
        let rest = report
            .strip_prefix(&format!(
                "Still waiting for a background store reader at {here}:"
            ))
            .unwrap_or_else(|| panic!("not a wait for the lane from this file: {report}"));
        assert!(
            rest.contains(&format!("s (held now by {here}:")) && rest.contains("), on thread "),
            "{report}"
        );
    }
}
