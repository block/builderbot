//! Keeping readers free for the UI.
//!
//! The store's readers are shared by everything that reads: commands a
//! person is waiting on, and services that poll on a timer. The polls used
//! to be able to take every reader, and when the machine was starved each
//! held its reader for tens of seconds, so a command that only listed the
//! projects waited behind them and the window froze.
//!
//! So reads come in two lanes. A read is in the foreground lane unless its
//! thread says otherwise, and may take any reader. Work nobody is waiting
//! on runs inside [`background_reads`], and those reads share a lane that
//! holds only so many readers at once: the pool less
//! [`RESERVED_FOR_FOREGROUND`] ([`BackgroundLane`]). A background read that finds its lane full
//! waits for another background read to finish, however many readers are
//! free. That wait is the point: it is a poll running late, not a frozen
//! window.
//!
//! The lane only counts. It does not pick a reader, and a foreground read
//! can still use every reader in the pool.
//!
//! A thread has one place in a lane, however many readers it holds. A
//! background read made while the thread still holds a reader is a mistake
//! (a store call made while a store connection is held), but it must not
//! wait for a second place: as many threads as the lane has places, each
//! holding one and waiting for another, would wait on each other for ever
//! and keep their readers from the UI as well. Such a read is logged as an
//! error and shares the place its thread has. It still takes a second
//! reader, which the lane does not count, so until it is fixed it can eat
//! into the readers kept for the foreground. This applies to reads inside
//! [`background_reads`], which is every background read the app makes. A
//! place asked for by name outside that scope, as a test does to fill the
//! lane from one thread, is counted every time.

use std::cell::{Cell, RefCell};
use std::panic::Location;
use std::ptr;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::deferred_log::store_log;
use super::timed_lock::{PoolWait, WaitStart};

/// Readers the background lane never takes, so a UI command finds one free
/// however many background reads are stuck.
pub(super) const RESERVED_FOR_FOREGROUND: usize = 2;

/// What a wait for the background lane is called in the log.
const WAITED_FOR: &str = "a background store reader";

/// Which readers a read may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadLane {
    /// Any reader.
    Foreground,
    /// A reader, while fewer than the lane's cap are held by background
    /// reads.
    Background,
}

thread_local! {
    /// Whether this thread is inside [`background_reads`].
    static IN_BACKGROUND: Cell<bool> = const { Cell::new(false) };
    /// The places this thread holds: the lane, by its address, and the call
    /// site of the read that took the place. A place borrows its lane and
    /// is given up on the thread that took it (it travels with a reader's
    /// guard, which is not `Send`), so an address here is a live lane's.
    static PLACES: RefCell<Vec<(usize, &'static Location<'static>)>> =
        const { RefCell::new(Vec::new()) };
}

impl ReadLane {
    /// The lane this thread's reads are in right now.
    pub(super) fn current() -> Self {
        if IN_BACKGROUND.with(Cell::get) {
            Self::Background
        } else {
            Self::Foreground
        }
    }
}

/// Run `work` with this thread's store reads in the background lane, for
/// work no person is waiting on: a sweep or poll on a timer. See the module
/// docs for what that costs the work and why.
///
/// It marks the thread, so it covers every store the work reads, and only
/// what `work` runs on this thread: a thread or task it spawns is in the
/// foreground lane unless it calls this itself. `work` is not async for
/// that reason, since a task can resume on another thread. Writes are not
/// affected.
pub fn background_reads<T>(work: impl FnOnce() -> T) -> T {
    /// Puts the thread back as it was, also if `work` panics.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            IN_BACKGROUND.with(|lane| lane.set(self.0));
        }
    }
    let _restore = Restore(IN_BACKGROUND.with(|lane| lane.replace(true)));
    work()
}

/// The count of readers held by background reads, and the wait for a place
/// among them.
pub(super) struct BackgroundLane {
    /// How many readers background reads may hold at once.
    cap: usize,
    /// The call site of each background read that holds a place.
    held: Mutex<Vec<&'static Location<'static>>>,
    /// Signalled, under `held`, each time a place is given up.
    left: Condvar,
}

/// A place in the background lane, given up when dropped.
pub(super) struct LanePlace<'a> {
    lane: &'a BackgroundLane,
    caller: &'static Location<'static>,
    /// `false` for a read made while its thread already held a place: it
    /// shares that one, and gives nothing up.
    counted: bool,
}

impl LanePlace<'_> {
    /// Whether this read shares the place of an earlier read its thread
    /// still holds, and so took none of its own.
    #[cfg(test)]
    pub(super) fn is_shared(&self) -> bool {
        !self.counted
    }
}

impl Drop for LanePlace<'_> {
    fn drop(&mut self) {
        if !self.counted {
            return;
        }
        let lane = self.lane.address();
        PLACES.with(|places| {
            let mut places = places.borrow_mut();
            if let Some(place) = places.iter().position(|(held, _)| *held == lane) {
                places.swap_remove(place);
            }
        });
        let mut held = self.lane.lock();
        if let Some(place) = held.iter().position(|holder| *holder == self.caller) {
            held.swap_remove(place);
        }
        drop(held);
        self.lane.left.notify_one();
    }
}

impl BackgroundLane {
    /// The lane for a pool of `readers`: all but
    /// [`RESERVED_FOR_FOREGROUND`] of them, and at least one, so that a
    /// small pool still serves background reads.
    pub(super) fn for_pool_of(readers: usize) -> Self {
        Self {
            cap: readers.saturating_sub(RESERVED_FOR_FOREGROUND).max(1),
            held: Mutex::new(Vec::new()),
            left: Condvar::new(),
        }
    }

    /// How many readers background reads may hold at once.
    #[cfg(test)]
    pub(super) fn cap(&self) -> usize {
        self.cap
    }

    /// What names this lane among a thread's places.
    fn address(&self) -> usize {
        ptr::from_ref(self) as usize
    }

    /// The call site of the read whose place in this lane the calling
    /// thread holds, if it holds one. A thread can hold several only by
    /// asking outside [`background_reads`]; this is then any one of them.
    fn place_of_this_thread(&self) -> Option<&'static Location<'static>> {
        let lane = self.address();
        PLACES.with(|places| {
            let places = places.borrow();
            places
                .iter()
                .find(|(held, _)| *held == lane)
                .map(|(_, caller)| *caller)
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<&'static Location<'static>>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The background reads holding a place right now, each call site once.
    fn holders(held: &[&'static Location<'static>]) -> PoolWait {
        let mut holders: Vec<&'static Location<'static>> = Vec::new();
        for holder in held {
            if !holders.contains(holder) {
                holders.push(holder);
            }
        }
        PoolWait {
            what: WAITED_FOR,
            holders,
        }
    }

    /// Take a place for the read at `caller`, waiting for one if the lane
    /// is full. With the place comes the wait, if there was one: what was
    /// waited for and who held the lane when it began, for the slow-lock
    /// report.
    ///
    /// A wait that goes on is reported while it lasts: `still_waiting` is
    /// called with whoever holds the lane by then, first once `start` is
    /// `report_after` old and then every `report_every`.
    ///
    /// A thread inside [`background_reads`] that already holds a place
    /// never waits here: its read shares that place (see the module docs).
    pub(super) fn enter(
        &self,
        caller: &'static Location<'static>,
        start: &WaitStart,
        report_after: Duration,
        report_every: Duration,
        mut still_waiting: impl FnMut(PoolWait),
    ) -> (LanePlace<'_>, Option<PoolWait>) {
        let nested = match ReadLane::current() {
            ReadLane::Background => self.place_of_this_thread(),
            ReadLane::Foreground => None,
        };
        if let Some(outer) = nested {
            // The outer reader is held: written when it is released.
            store_log!(
                Error,
                "{caller} read the store in the background lane while its thread still held \
                 the reader taken at {outer}: a store call made while a store connection is \
                 held. It shares that read's place in the lane and takes a second reader."
            );
            let place = LanePlace {
                lane: self,
                caller,
                counted: false,
            };
            return (place, None);
        }
        let mut held = self.lock();
        let mut wait = None;
        let mut report_at = start.began + report_after;
        while held.len() >= self.cap {
            wait.get_or_insert_with(|| Self::holders(&held));
            let until_report = report_at.saturating_duration_since(Instant::now());
            held = self
                .left
                .wait_timeout(held, until_report)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if held.len() >= self.cap && Instant::now() >= report_at {
                // Not with `held` locked: every place given up takes it. The
                // loop looks again before it next sleeps, so a place given
                // up meanwhile is not missed.
                let holders = Self::holders(&held);
                drop(held);
                still_waiting(holders);
                report_at = Instant::now() + report_every;
                held = self.lock();
            }
        }
        held.push(caller);
        drop(held);
        let lane = self.address();
        PLACES.with(|places| places.borrow_mut().push((lane, caller)));
        let place = LanePlace {
            lane: self,
            caller,
            counted: true,
        };
        (place, wait)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_is_in_the_background_lane_only_inside_the_scope() {
        assert_eq!(ReadLane::current(), ReadLane::Foreground);
        let inside = background_reads(|| {
            // Nested scopes stay in the lane until the outermost ends.
            assert_eq!(background_reads(ReadLane::current), ReadLane::Background);
            ReadLane::current()
        });
        assert_eq!(inside, ReadLane::Background);
        assert_eq!(ReadLane::current(), ReadLane::Foreground);
    }

    #[test]
    fn the_scope_ends_when_its_work_panics() {
        let panicked = std::panic::catch_unwind(|| background_reads(|| panic!("the work failed")));
        assert!(panicked.is_err());
        assert_eq!(ReadLane::current(), ReadLane::Foreground);
    }

    #[test]
    fn the_scope_does_not_reach_a_thread_its_work_spawns() {
        let spawned = background_reads(|| std::thread::spawn(ReadLane::current).join().unwrap());
        assert_eq!(spawned, ReadLane::Foreground);
    }

    #[test]
    fn the_lane_leaves_readers_for_the_foreground() {
        let cap = |readers| BackgroundLane::for_pool_of(readers).cap();
        assert_eq!(cap(6), 4);
        assert_eq!(cap(4), 2);
        // A pool too small to reserve from still serves background reads.
        assert_eq!(cap(2), 1);
        assert_eq!(cap(1), 1);
    }

    #[test]
    fn a_place_is_given_up_when_dropped() {
        let lane = BackgroundLane::for_pool_of(3);
        let here = Location::caller();
        let enter = || {
            lane.enter(
                here,
                &WaitStart::now(),
                Duration::from_secs(60),
                Duration::from_secs(60),
                |_| panic!("nothing waited long enough to report"),
            )
        };
        let (place, wait) = enter();
        assert!(wait.is_none(), "the lane was empty");
        assert_eq!(lane.lock().len(), 1);
        drop(place);
        assert!(lane.lock().is_empty());
        let (_place, wait) = enter();
        assert!(wait.is_none(), "the place was given back");
    }

    /// A thread that holds a place and asks again shares it. With a place
    /// each, as many such threads as the lane has places would wait on each
    /// other for ever.
    #[test]
    fn a_thread_that_holds_a_place_shares_it_with_its_next_read() {
        fn enter(lane: &BackgroundLane) -> (LanePlace<'_>, Option<PoolWait>) {
            lane.enter(
                Location::caller(),
                &WaitStart::now(),
                Duration::from_secs(60),
                Duration::from_secs(60),
                |_| panic!("nothing waited long enough to report"),
            )
        }
        let lane = BackgroundLane::for_pool_of(3);
        assert_eq!(lane.cap(), 1);
        background_reads(|| shares_its_place(&lane, enter));

        // Outside the scope every request is counted, which is how a test
        // fills a lane from one thread.
        let wide = BackgroundLane::for_pool_of(4);
        let (first, _) = enter(&wide);
        let (second, _) = enter(&wide);
        assert!(!first.is_shared() && !second.is_shared());
        assert_eq!(wide.lock().len(), 2);
    }

    fn shares_its_place(
        lane: &BackgroundLane,
        enter: fn(&BackgroundLane) -> (LanePlace<'_>, Option<PoolWait>),
    ) {
        let (outer, _) = enter(lane);
        assert!(!outer.is_shared());
        // The lane is full, and this thread is who fills it.
        let (inner, wait) = enter(lane);
        assert!(inner.is_shared());
        assert!(wait.is_none(), "it did not wait for its own place");
        assert_eq!(lane.lock().len(), 1);

        // The shared place gives nothing up: the lane stays full for other
        // threads until the first read ends.
        drop(inner);
        assert_eq!(lane.lock().len(), 1);
        assert!(lane.place_of_this_thread().is_some());
        drop(outer);
        assert!(lane.lock().is_empty());
        assert!(lane.place_of_this_thread().is_none());
        assert!(!enter(lane).0.is_shared());

        // A place in one lane is not a place in another store's.
        let other = BackgroundLane::for_pool_of(3);
        let (held, _) = enter(lane);
        assert!(!enter(&other).0.is_shared());

        // Nor another thread's: that one waits its turn.
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                let (place, wait) = background_reads(|| enter(lane));
                (place.is_shared(), wait.is_some())
            });
            std::thread::sleep(Duration::from_millis(50));
            assert!(!waiter.is_finished(), "another thread waits for the place");
            drop(held);
            assert_eq!(waiter.join().unwrap(), (false, true));
        });
    }
}
