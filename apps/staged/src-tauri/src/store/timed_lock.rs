//! The store's connection lock, timed.
//!
//! Every store method takes the one connection lock, runs its SQL and lets
//! go. A hold is normally a fraction of a millisecond, so a slow one stalls
//! every other caller, session threads included: a session thread waiting
//! here reads no agent output and fires no setup timer. [`TimedMutex`] times
//! each acquisition, separately as the wait for the lock and the hold after
//! it, and logs any that is slow with the store method that took it (its
//! `lock()` call site) and, for a slow wait, the call site that held the lock
//! when the wait began. A slow wait with a fast hold points at contention; a
//! slow hold points at the holder being slow (a heavy query, I/O, or its
//! thread not being scheduled).
//!
//! The store has more than one connection (the write connection and a few
//! readers, see [`super::connections`]), each behind its own [`TimedMutex`];
//! each is named, and a report says which one it was. A read that found
//! every reader busy waited for any of them, not for the one it ended up
//! with, and its report says so and names what held them all ([`PoolWait`]).
//!
//! A slow report also says what the hold cost (the thread's CPU time, pages
//! SQLite read, time in checkpoints), which thread it was on, who the work
//! was for where that was named (see [`super::caller`]), and how the
//! machine and process were doing, so a starved thread can be told from a
//! heavy query (see [`super::diagnostics`]). For that each acquisition
//! takes a few cheap baselines; the rest is gathered only for a report.
//!
//! A thread that asks for a lock it already holds would wait for itself for
//! ever, and take every later caller with it. [`TimedMutex::lock`] panics
//! instead, naming both call sites. The writer thread's reads take the
//! write connection (see [`super::Store::read_conn`]), so there a job that
//! uses the store while it holds a connection is this mistake.
//!
//! That panic, like any other under a guard, unwinds through the guard and
//! poisons the lock. Callers take the write connection with
//! `lock().unwrap()`, so left poisoned it would fail every later write until
//! the app restarted: one bad job would end the store. A lock built with
//! [`TimedMutex::recovering_from_poison`] instead clears the poison at the
//! next acquisition, puts what it guards back in order, logs it, and
//! carries on. The panic has already been reported where it happened.
//!
//! Nothing here logs while a lock is held: a log call writes to the log
//! file, behind any other thread that is logging, and would keep the
//! connection that long.
//! A guard's own slow report is made after its release, and so is anything
//! store code logged during the hold (see [`super::deferred_log`]). The
//! release is one value, [`Held`], made the moment the lock is acquired, so
//! a panic before the guard exists or in the guard's drop releases the lock
//! and writes those lines the same way.
//!
//! In the load-test harness build the write connection's lock also records
//! every wait and hold in the harness's metrics (see
//! [`TimedMutex::recording_perf_metrics`]): its wait is the write path's
//! delay under load.

use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use super::deferred_log::{self, store_log};
use super::diagnostics::process_usage::{self, UsageSample};
use super::diagnostics::{self, HoldBaseline};

/// A wait or hold at least this long is logged.
const SLOW_LOCK: Duration = Duration::from_millis(500);

/// When a wait for a lock began, with what a report of it will be measured
/// from.
pub(crate) struct WaitStart {
    pub(crate) began: Instant,
    /// The process's counters at about that moment.
    usage: Option<UsageSample>,
}

impl WaitStart {
    pub(crate) fn now() -> Self {
        let began = Instant::now();
        Self {
            began,
            usage: process_usage::baseline(began),
        }
    }

    /// The end of a report on this wait, made while it is still going on
    /// (see [`diagnostics::slow_context`]).
    pub(crate) fn slow_context(&self) -> String {
        diagnostics::slow_context(self.began, self.usage.as_ref())
    }
}

/// A wait for whichever lock of a pool frees first, begun when all of them
/// were found held.
pub(crate) struct PoolWait {
    /// What was waited for, for the report ("any store reader").
    pub(crate) what: &'static str,
    /// The call sites that held the pool's locks when the wait began, each
    /// once (several locks are often held from one place).
    pub(crate) holders: Vec<&'static Location<'static>>,
}

impl PoolWait {
    /// A wait for `what`, any of `locks`, begun after finding each one
    /// held: who holds them now. A lock released in the meantime has no
    /// holder to name, so this can be fewer call sites than held them. It
    /// is a sample taken once: over a long wait the locks may change hands
    /// many times, and a slow hold is reported on the lock itself.
    pub(crate) fn begin<T>(what: &'static str, locks: &[TimedMutex<T>]) -> Self {
        let mut holders: Vec<&'static Location<'static>> = Vec::new();
        for holder in locks.iter().filter_map(TimedMutex::holder_location) {
            if !holders.contains(&holder) {
                holders.push(holder);
            }
        }
        Self { what, holders }
    }
}

/// What an acquisition waited for, and who held it when the wait began.
enum WaitedFor {
    /// The lock itself.
    ThisLock {
        holder_at_entry: Option<&'static Location<'static>>,
    },
    /// Any lock of a pool; the one acquired is whichever freed first.
    AnyOf(PoolWait),
}

/// A number that names the calling thread for as long as it runs, and is
/// never 0: the address of one of its thread-locals.
fn thread_token() -> usize {
    thread_local! {
        static TOKEN: u8 = const { 0 };
    }
    TOKEN.with(|token| ptr::from_ref(token) as usize)
}

/// A [`Mutex`] whose acquisitions are timed and slow ones logged.
pub(crate) struct TimedMutex<T> {
    inner: Mutex<T>,
    /// The `lock()` call site of the current holder; null while free.
    holder: AtomicPtr<Location<'static>>,
    /// The [`thread_token`] of the thread holding the lock; 0 while free.
    holder_thread: AtomicUsize,
    /// Which lock this is, for the report ("the write connection").
    name: String,
    /// Reads how many pages the guarded connection has read so far, for
    /// locks that guard one (see [`Self::counting_pages_read`]).
    pages_read: Option<fn(&T) -> Option<u64>>,
    /// Puts the guarded value back in order after a panic under the lock
    /// (see [`Self::recovering_from_poison`]). `None` leaves the lock
    /// poisoned, as a [`Mutex`] is.
    recover: Option<fn(&mut T)>,
    /// Threads inside [`Self::lock`] that do not have the lock yet, so a
    /// test can tell that another thread has reached the lock and is
    /// waiting on it.
    #[cfg(test)]
    waiting: AtomicUsize,
    /// Told of each [`Self::lock`], for a test watching where a store's
    /// writes are made (see [`super::call_watch`]).
    #[cfg(test)]
    watch: Option<std::sync::Arc<super::call_watch::CallWatch>>,
    /// Record waits and holds in the load-test harness's metrics.
    #[cfg(feature = "perf-harness")]
    perf_metrics: bool,
}

impl<T> TimedMutex<T> {
    pub(crate) fn new(value: T, name: impl Into<String>) -> Self {
        Self {
            inner: Mutex::new(value),
            holder: AtomicPtr::new(ptr::null_mut()),
            holder_thread: AtomicUsize::new(0),
            name: name.into(),
            pages_read: None,
            recover: None,
            #[cfg(test)]
            waiting: AtomicUsize::new(0),
            #[cfg(test)]
            watch: None,
            #[cfg(feature = "perf-harness")]
            perf_metrics: false,
        }
    }

    /// Tell `watch` of each [`Self::lock`], as a write: for the write
    /// connection.
    #[cfg(test)]
    pub(crate) fn watched_by(
        mut self,
        watch: std::sync::Arc<super::call_watch::CallWatch>,
    ) -> Self {
        self.watch = Some(watch);
        self
    }

    /// Report how many pages a slow hold read. `pages_read` gives the
    /// guarded value's running count; it is called with the lock held, on
    /// every acquisition, so it must be cheap.
    pub(crate) fn counting_pages_read(mut self, pages_read: fn(&T) -> Option<u64>) -> Self {
        self.pages_read = Some(pages_read);
        self
    }

    /// Do not stay poisoned. When a holder panicked, the next
    /// [`Self::lock`] clears the poison, calls `recover` on the guarded
    /// value with the lock held, and returns `Ok`. `recover` undoes
    /// whatever a holder can leave half-done; for a connection that is an
    /// open transaction.
    pub(crate) fn recovering_from_poison(mut self, recover: fn(&mut T)) -> Self {
        self.recover = Some(recover);
        self
    }

    /// Record this lock's waits and holds in the load-test harness's metrics.
    /// Only the write connection's: every write waits on it.
    #[cfg(feature = "perf-harness")]
    pub(crate) fn recording_perf_metrics(mut self) -> Self {
        self.perf_metrics = true;
        self
    }

    /// The lock if it is free right now, without waiting; `None` if another
    /// thread holds it. A poisoned lock is taken like a free one: what it
    /// guards is a connection, which a panic does not leave half-changed.
    #[cfg(test)]
    #[track_caller]
    pub(crate) fn try_lock(&self) -> Option<TimedGuard<'_, T>> {
        self.try_lock_waiting_since(&WaitStart::now(), None)
    }

    /// [`Self::try_lock`] for a caller that has been waiting for this lock
    /// or one like it since `start` (a pool handing out whichever of its
    /// locks frees first): the wait is timed from then, so a slow one is
    /// still reported. `pool_wait` is that wait when every lock of the pool
    /// was held (`None` for a first look that may find one free); a slow
    /// wait is then reported as one for any of them, with who held them.
    #[track_caller]
    pub(crate) fn try_lock_waiting_since(
        &self,
        start: &WaitStart,
        pool_wait: Option<&PoolWait>,
    ) -> Option<TimedGuard<'_, T>> {
        let caller = Location::caller();
        let guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poison)) => poison.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let waited_for = match pool_wait {
            Some(wait) => WaitedFor::AnyOf(PoolWait {
                what: wait.what,
                holders: wait.holders.clone(),
            }),
            None => WaitedFor::ThisLock {
                holder_at_entry: None,
            },
        };
        Some(self.guard(guard, caller, waited_for, start.began, start.usage))
    }

    /// [`Mutex::lock`], timed against the caller's location.
    ///
    /// Panics if the calling thread already holds the lock, which would
    /// otherwise never return.
    ///
    /// `Err` only for a poisoned lock that does not recover (see
    /// [`Self::recovering_from_poison`]).
    // The error is the guard itself, as with `Mutex::lock`: it is returned
    // by value either way, and boxing it would allocate on every lock.
    #[allow(clippy::result_large_err)]
    #[track_caller]
    pub(crate) fn lock(&self) -> LockResult<TimedGuard<'_, T>> {
        let caller = Location::caller();
        let holder_at_entry = self.holder_location();
        // Only this thread stores its own token, and it clears it on
        // release, so a match means the holder is this thread.
        if self.holder_thread.load(Ordering::Relaxed) == thread_token() {
            let held_at = holder_at_entry.map_or_else(String::new, |at| format!(" at {at}"));
            panic!(
                "{caller} asked for {} on the thread that already holds it{held_at}: a store \
                 call made while a store connection is held",
                self.name
            );
        }
        #[cfg(test)]
        if let Some(watch) = &self.watch {
            watch.note_write(caller);
        }
        let start = WaitStart::now();
        #[cfg(test)]
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let (guard, poisoned, recover) = match self.inner.lock() {
            Ok(guard) => (guard, false, None),
            Err(poison) => {
                let guard = poison.into_inner();
                match self.recover {
                    Some(recover) => {
                        self.inner.clear_poison();
                        (guard, false, Some(recover))
                    }
                    None => (guard, true, None),
                }
            }
        };
        #[cfg(test)]
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        let mut guard = self.guard(
            guard,
            caller,
            WaitedFor::ThisLock { holder_at_entry },
            start.began,
            start.usage,
        );
        if let Some(recover) = recover {
            // On the guard, so the lock counts as held: this line and any
            // `recover` logs are written when the caller releases it.
            recover(&mut guard);
            store_log!(
                Error,
                "A thread panicked while it held {}; the lock was recovered for {caller} and \
                 stays in use",
                self.name
            );
        }
        if poisoned {
            Err(PoisonError::new(guard))
        } else {
            Ok(guard)
        }
    }

    /// The guard for a lock just acquired.
    fn guard<'a>(
        &'a self,
        guard: MutexGuard<'a, T>,
        caller: &'static Location<'static>,
        waited_for: WaitedFor,
        began: Instant,
        usage_at_wait: Option<UsageSample>,
    ) -> TimedGuard<'a, T> {
        let acquired = Instant::now();
        // First, ahead of anything that could panic: from here the lock is
        // released, and the thread's count of it given back, by this value
        // being dropped, whether in the guard or by an unwind out of here.
        let held = Held {
            owner: self,
            guard,
            _counted: deferred_log::Hold::take(),
        };
        let baseline = HoldBaseline::take(self.pages_read(&held.guard));
        self.holder
            .store(ptr::from_ref(caller).cast_mut(), Ordering::Relaxed);
        self.holder_thread.store(thread_token(), Ordering::Relaxed);
        #[cfg(feature = "perf-harness")]
        if self.perf_metrics {
            crate::perf_harness::metrics::store_lock_waited(acquired.duration_since(began));
        }
        TimedGuard {
            held: Some(held),
            owner: self,
            caller,
            waited_for,
            waited: acquired.duration_since(began),
            acquired,
            baseline,
            usage_at_wait,
        }
    }

    /// The guarded connection's count of pages read, if this lock has one.
    fn pages_read(&self, value: &T) -> Option<u64> {
        self.pages_read.and_then(|read| read(value))
    }

    /// Which lock this is.
    #[cfg(test)]
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// How many threads are in [`Self::lock`] without the lock yet. One
    /// counted here has got as far as the lock, whatever it did before.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// The `lock()` call site holding the lock right now, if it is held.
    fn holder_location(&self) -> Option<&'static Location<'static>> {
        let holder = self.holder.load(Ordering::Relaxed);
        // SAFETY: only ever null or a `&'static Location` stored by `lock`.
        unsafe { holder.as_ref() }
    }
}

/// A [`TimedMutex`] while it is held, from the moment it is acquired:
/// dropping this is the release, and the only one. It is dropped by the
/// guard's drop, or by the unwind if something panics before the guard
/// exists or in the guard's drop before it gets that far.
///
/// The fields are dropped in the order written, after [`Drop::drop`] has
/// run: the lock stops naming a holder, the lock is released, and then the
/// thread's count of the connections it holds comes down, which writes
/// what it logged under them. So nothing is written with the lock held, a
/// thread is never left counted as holding a lock it has let go of, and
/// the lock is never left naming a thread that has.
struct Held<'a, T> {
    owner: &'a TimedMutex<T>,
    guard: MutexGuard<'a, T>,
    /// After `guard`: see above. Never read, only dropped.
    _counted: deferred_log::Hold,
}

impl<T> Drop for Held<'_, T> {
    fn drop(&mut self) {
        self.owner.holder.store(ptr::null_mut(), Ordering::Relaxed);
        self.owner.holder_thread.store(0, Ordering::Relaxed);
    }
}

/// A held [`TimedMutex`]. Derefs to the protected value.
pub(crate) struct TimedGuard<'a, T> {
    /// `Some` until dropped; taken so the lock is released before logging.
    held: Option<Held<'a, T>>,
    owner: &'a TimedMutex<T>,
    caller: &'static Location<'static>,
    waited_for: WaitedFor,
    waited: Duration,
    acquired: Instant,
    /// What the hold is measured from.
    baseline: HoldBaseline,
    /// The process's counters at about when the wait began.
    usage_at_wait: Option<UsageSample>,
}

impl<T> TimedGuard<'_, T> {
    /// What the hold has cost so far (see [`diagnostics::HoldStats`]).
    fn hold_stats(&self) -> diagnostics::HoldStats {
        let pages_read = self
            .held
            .as_ref()
            .and_then(|held| self.owner.pages_read(&held.guard));
        self.baseline.elapsed(pages_read)
    }

    /// The pages this hold has read so far, for tests of the count.
    #[cfg(test)]
    pub(crate) fn pages_read_so_far(&self) -> Option<u64> {
        self.hold_stats().pages_read
    }

    /// The report for this acquisition if it is released now, were a wait
    /// or hold of `threshold` slow.
    #[cfg(test)]
    pub(crate) fn report_if_slower_than(&self, threshold: Duration) -> Option<String> {
        self.report(self.acquired.elapsed(), threshold)
    }

    /// The report for this acquisition, having held for `held`, if its
    /// wait or hold was at least `threshold`. A slow hold says what it
    /// cost, which is read from what the lock guards: call this before
    /// releasing it.
    fn report(&self, held: Duration, threshold: Duration) -> Option<String> {
        let mut report = slow_lock_report(
            &self.owner.name,
            self.caller,
            &self.waited_for,
            self.waited,
            held,
            threshold,
        )?;
        if held >= threshold {
            report.push_str(&self.hold_stats().to_string());
        }
        Some(report)
    }
}

impl<T> Deref for TimedGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.held.as_ref().expect("guard is held until drop").guard
    }
}

impl<T> DerefMut for TimedGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.held.as_mut().expect("guard is held until drop").guard
    }
}

impl<T> Drop for TimedGuard<'_, T> {
    fn drop(&mut self) {
        let held = self.acquired.elapsed();
        // `None` for an ordinary acquisition, which is measured no further.
        // If this panics, `held` is dropped by the unwind.
        let report = self.report(held, SLOW_LOCK);
        // The release, and after it what the hold logged is written,
        // unless the thread holds another connection still.
        drop(self.held.take());
        #[cfg(feature = "perf-harness")]
        if self.owner.perf_metrics {
            crate::perf_harness::metrics::store_lock_held(held);
        }
        if let Some(report) = report {
            // After the release: this makes system calls, and a slow
            // acquisition has held others up long enough. If the thread
            // holds another connection, it waits for that one's release.
            // The wait began `waited` before the lock was acquired.
            let began = self
                .acquired
                .checked_sub(self.waited)
                .unwrap_or(self.acquired);
            store_log!(
                Warn,
                "{report}, {}",
                diagnostics::slow_context(began, self.usage_at_wait.as_ref())
            );
        }
    }
}

/// The log line for an acquisition that waited or held at least `threshold`,
/// or `None` for an ordinary one.
///
/// `name` is the lock that was acquired, which is what was held. A slow
/// wait says what held the lock when it began; a slow wait on a pool was
/// for any of its locks, so it says that and which call sites were seen
/// holding them (see [`PoolWait::begin`] for what that leaves out), and `name`
/// is only the one that happened to free first.
fn slow_lock_report(
    name: &str,
    caller: &Location<'_>,
    waited_for: &WaitedFor,
    waited: Duration,
    held: Duration,
    threshold: Duration,
) -> Option<String> {
    if waited < threshold && held < threshold {
        return None;
    }
    let wait = match waited_for {
        _ if waited < threshold => String::new(),
        WaitedFor::ThisLock {
            holder_at_entry: Some(holder),
        } => format!(" (held by {holder} when the wait began)"),
        WaitedFor::ThisLock {
            holder_at_entry: None,
        } => String::new(),
        WaitedFor::AnyOf(PoolWait { what, holders }) if holders.is_empty() => {
            format!(" for {what}")
        }
        WaitedFor::AnyOf(PoolWait { what, holders }) => {
            let holders: Vec<String> = holders.iter().map(ToString::to_string).collect();
            format!(
                " for {what} (held by {} when the wait began)",
                holders.join(", ")
            )
        }
    };
    Some(format!(
        "Slow store lock on {name} at {caller}: waited {:.3}s{wait}, held {:.3}s",
        waited.as_secs_f64(),
        held.as_secs_f64()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn this_lock(holder_at_entry: Option<&'static Location<'static>>) -> WaitedFor {
        WaitedFor::ThisLock { holder_at_entry }
    }

    #[test]
    fn ordinary_acquisitions_are_not_reported() {
        let here = Location::caller();
        assert_eq!(
            slow_lock_report(
                "the write connection",
                here,
                &this_lock(None),
                Duration::from_millis(1),
                Duration::from_millis(2),
                SLOW_LOCK
            ),
            None
        );
    }

    #[test]
    fn a_slow_wait_names_the_holder_and_a_slow_hold_does_not() {
        let caller = Location::caller();
        let holder = Location::caller();
        let waited = slow_lock_report(
            "the write connection",
            caller,
            &this_lock(Some(holder)),
            Duration::from_millis(12_300),
            Duration::from_micros(100),
            SLOW_LOCK,
        )
        .expect("a slow wait is reported");
        assert_eq!(
            waited,
            format!("Slow store lock on the write connection at {caller}: waited 12.300s (held by {holder} when the wait began), held 0.000s")
        );

        let held = slow_lock_report(
            "store reader 2",
            caller,
            &this_lock(Some(holder)),
            Duration::ZERO,
            Duration::from_millis(1400),
            SLOW_LOCK,
        )
        .expect("a slow hold is reported");
        assert_eq!(
            held,
            format!("Slow store lock on store reader 2 at {caller}: waited 0.000s, held 1.400s")
        );
    }

    /// A read that found every reader busy waited for any of them. The
    /// report says that, names what held them, and still names the reader
    /// it got, which is the one a slow hold would be on.
    #[test]
    fn a_slow_pool_wait_reads_as_a_wait_for_any_lock_and_names_the_holders() {
        let caller = Location::caller();
        let first = Location::caller();
        let second = Location::caller();
        let pooled = |holders: Vec<&'static Location<'static>>| {
            WaitedFor::AnyOf(PoolWait {
                what: "any store reader",
                holders,
            })
        };
        let report = |waited_for: &WaitedFor, waited_ms: u64, held_ms: u64| {
            slow_lock_report(
                "store reader 2",
                caller,
                waited_for,
                Duration::from_millis(waited_ms),
                Duration::from_millis(held_ms),
                SLOW_LOCK,
            )
        };

        assert_eq!(
            report(&pooled(vec![first, second]), 12_300, 0).unwrap(),
            format!(
                "Slow store lock on store reader 2 at {caller}: waited 12.300s for any store \
                 reader (held by {first}, {second} when the wait began), held 0.000s"
            )
        );
        // Every holder had let go by the time they were looked up.
        assert_eq!(
            report(&pooled(vec![]), 700, 0).unwrap(),
            format!(
                "Slow store lock on store reader 2 at {caller}: waited 0.700s for any store \
                 reader, held 0.000s"
            )
        );
        // A short wait and a slow hold: the hold is this reader's.
        assert_eq!(
            report(&pooled(vec![first]), 20, 1400).unwrap(),
            format!("Slow store lock on store reader 2 at {caller}: waited 0.020s, held 1.400s")
        );
        assert_eq!(report(&pooled(vec![first]), 20, 20), None);
    }

    /// A slow hold says what it cost; a slow wait with a quick hold does
    /// not, since the cost was someone else's.
    #[test]
    fn a_slow_hold_reports_the_pages_it_read() {
        let mutex = TimedMutex::new(100u64, "test").counting_pages_read(|pages| Some(*pages));
        let mut guard = mutex.lock().unwrap();
        *guard += 7;
        assert_eq!(guard.pages_read_so_far(), Some(7));
        let report = guard
            .report_if_slower_than(Duration::ZERO)
            .expect("a zero threshold reports everything");
        let (_, cost) = report
            .split_once(", held ")
            .and_then(|(_, held)| held.split_once("s ("))
            .unwrap_or_else(|| panic!("no hold cost: {report}"));
        assert!(cost.ends_with("7 pages read)"), "{report}");
        #[cfg(unix)]
        assert!(cost.contains("s on CPU, "), "{report}");

        // Not slow by this threshold: no report at all.
        assert_eq!(guard.report_if_slower_than(Duration::from_secs(3600)), None);
        drop(guard);

        // A lock that guards no connection has no pages to count.
        let plain = TimedMutex::new(1, "test");
        let guard = plain.lock().unwrap();
        assert_eq!(guard.pages_read_so_far(), None);
        let report = guard.report_if_slower_than(Duration::ZERO).unwrap();
        assert!(!report.contains("pages read"), "{report}");
    }

    #[test]
    fn a_pool_wait_names_each_holding_call_site_once() {
        let locks = [
            TimedMutex::new(1, "one"),
            TimedMutex::new(2, "two"),
            TimedMutex::new(3, "three"),
        ];
        let free = PoolWait::begin("any lock", &locks);
        assert!(free.holders.is_empty());

        let same_place: Vec<_> = locks[..2].iter().map(|lock| lock.lock().unwrap()).collect();
        let elsewhere = locks[2].lock().unwrap();
        let wait = PoolWait::begin("any lock", &locks);
        assert_eq!(wait.what, "any lock");
        assert_eq!(
            wait.holders,
            vec![same_place[0].caller, elsewhere.caller],
            "two locks taken from one call site are one holder"
        );
        assert_ne!(same_place[0].caller, elsewhere.caller);
    }

    #[test]
    fn the_holder_is_recorded_while_held_and_cleared_on_release() {
        let mutex = TimedMutex::new(1, "test");
        assert!(mutex.holder_location().is_none());
        {
            let mut guard = mutex.lock().unwrap();
            *guard += 1;
            let holder = mutex.holder_location().expect("held");
            assert_eq!(holder.file(), file!());
        }
        assert!(mutex.holder_location().is_none());
        assert_eq!(*mutex.lock().unwrap(), 2);
    }

    #[test]
    fn try_lock_takes_a_free_lock_and_passes_on_a_held_one() {
        let mutex = TimedMutex::new(1, "test");
        let held = mutex.lock().unwrap();
        assert!(mutex.try_lock().is_none());
        drop(held);
        let mut guard = mutex.try_lock().expect("free");
        *guard += 1;
        assert_eq!(mutex.holder_location().expect("held").file(), file!());
        drop(guard);
        assert_eq!(*mutex.lock().unwrap(), 2);
    }

    /// Asking again for a lock the thread holds panics with both call
    /// sites instead of hanging. Another thread just waits, and the same
    /// thread may take the lock again once it has let go.
    #[test]
    fn locking_twice_on_one_thread_panics_instead_of_hanging() {
        let mutex = std::sync::Arc::new(TimedMutex::new(7, "the test lock"));
        let twice = std::sync::Arc::clone(&mutex);
        let panicked = std::thread::spawn(move || {
            let _held = twice.lock().unwrap();
            let _again = twice.lock();
        })
        .join()
        .expect_err("the second lock must panic");
        let message = panicked
            .downcast_ref::<String>()
            .expect("a formatted panic message");
        let here = file!();
        assert!(
            message.starts_with(&format!("{here}:"))
                && message.contains(" asked for the test lock on the thread that already holds it")
                && message.contains(&format!(" at {here}:")),
            "{message}"
        );

        // The panic unwound through the first guard, which poisons the lock
        // and releases it.
        let held = mutex.lock().unwrap_or_else(PoisonError::into_inner);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| *mutex.lock().unwrap_or_else(PoisonError::into_inner));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!waiter.is_finished(), "another thread waits its turn");
            drop(held);
            assert_eq!(waiter.join().unwrap(), 7);
        });
        assert_eq!(*mutex.lock().unwrap_or_else(PoisonError::into_inner), 7);
    }

    /// One panic under a recovering lock is not the end of it: the next
    /// caller gets `Ok`, after `recover` has run once on the value, and the
    /// lock is not poisoned for the callers after that. This is the write
    /// connection after a relock on the writer thread.
    #[test]
    fn a_recovering_lock_is_usable_after_a_holder_panics() {
        let mutex = std::sync::Arc::new(
            TimedMutex::new(7, "the test lock").recovering_from_poison(|value| *value += 100),
        );
        let twice = std::sync::Arc::clone(&mutex);
        std::thread::spawn(move || {
            let _held = twice.lock().unwrap();
            let _again = twice.lock();
        })
        .join()
        .expect_err("the second lock must panic");

        assert_eq!(*mutex.lock().expect("recovered, not poisoned"), 107);
        assert_eq!(
            *mutex.lock().expect("and not poisoned afterwards"),
            107,
            "recovery runs once per panic"
        );
        assert!(mutex.try_lock().is_some());

        // A second panic is recovered from as well.
        let again = std::sync::Arc::clone(&mutex);
        let _ = std::thread::spawn(move || {
            let _held = again.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        assert_eq!(*mutex.lock().unwrap(), 207);
    }

    /// Recovery runs with the lock held, so what it logs, and the line that
    /// says the lock was recovered, are written once the recovering caller
    /// has released it.
    #[test]
    fn a_recovery_is_logged_after_the_recovering_hold_ends() {
        use crate::store::deferred_log::capture;
        use std::cell::RefCell;
        use std::rc::Rc;

        let mutex = std::sync::Arc::new(
            TimedMutex::new(7, "the test lock").recovering_from_poison(|_| {
                store_log!(Error, "recovering");
            }),
        );
        let poisoner = std::sync::Arc::clone(&mutex);
        let _ = std::thread::spawn(move || {
            let _held = poisoner.lock().unwrap();
            panic!("poison the lock");
        })
        .join();

        // Each line, and whether the lock was free when it was written.
        let written: Rc<RefCell<Vec<(String, bool)>>> = Rc::default();
        let _capturing = capture::lines({
            let mutex = std::sync::Arc::clone(&mutex);
            let written = Rc::clone(&written);
            move |_, line| {
                let free = mutex.try_lock().is_some();
                written.borrow_mut().push((line.to_string(), free));
            }
        });

        let held = mutex.lock().expect("recovered, not poisoned");
        assert!(written.borrow().is_empty(), "{:?}", written.borrow());
        drop(held);

        let written = written.borrow();
        assert!(
            written.iter().all(|(_, free)| *free),
            "the lock was released before anything was written: {written:?}"
        );
        // On a loaded machine the hold itself can be slow and say so too.
        let lines: Vec<&str> = written
            .iter()
            .map(|(line, _)| line.as_str())
            .filter(|line| !line.starts_with("Slow store lock"))
            .collect();
        let [recovering, recovered] = lines.as_slice() else {
            panic!("two lines: {written:?}");
        };
        assert_eq!(*recovering, "recovering");
        assert!(
            recovered.starts_with("A thread panicked while it held the test lock; "),
            "{recovered}"
        );
    }

    /// The whole path of a slow report, from a hold that really was slow to
    /// the line that is written: it names who the hold was for, and ends
    /// with how late the heartbeat woke while it lasted.
    #[test]
    fn a_slow_hold_is_reported_with_its_caller_and_the_heartbeat() {
        use crate::store::caller::{self, Caller};
        use crate::store::deferred_log::capture;
        use std::cell::RefCell;
        use std::rc::Rc;

        diagnostics::heartbeat::start();
        let mutex = TimedMutex::new(7, "the test lock");
        let written: Rc<RefCell<Vec<String>>> = Rc::default();
        let _capturing = capture::lines({
            let written = Rc::clone(&written);
            move |_, line| written.borrow_mut().push(line.to_string())
        });

        caller::named(Caller::web_route("get_session_messages"), || {
            let _held = mutex.lock().unwrap();
            std::thread::sleep(SLOW_LOCK + Duration::from_millis(50));
        });

        let written = written.borrow();
        let [report] = written.as_slice() else {
            panic!("one line: {written:?}");
        };
        assert!(
            report.starts_with("Slow store lock on the test lock"),
            "{report}"
        );
        assert!(
            report.contains("), for web route /api/invoke/get_session_messages; "),
            "{report}"
        );
        assert!(
            report.contains("; scheduling heartbeat over the last "),
            "{report}"
        );
    }

    /// A lock whose page count panics the next time it is read, once `true`
    /// is stored in it. The count is read as the lock is taken, before
    /// there is a guard, and again for the report of a slow hold, in the
    /// guard's drop before the release.
    fn lock_whose_page_count_can_panic() -> TimedMutex<std::cell::Cell<bool>> {
        TimedMutex::new(std::cell::Cell::new(false), "the test lock").counting_pages_read(|panic| {
            assert!(!panic.take(), "the page count could not be read");
            Some(0)
        })
    }

    /// Lines as they were written, each with whether a lock was free at
    /// that moment.
    type WrittenWithLockFree = std::rc::Rc<std::cell::RefCell<Vec<(String, bool)>>>;

    /// Each line the calling thread writes while the second value lives,
    /// and whether `lock` was free when it was written.
    fn lines_and_whether_the_lock_was_free<T: 'static>(
        lock: &std::sync::Arc<TimedMutex<T>>,
    ) -> (
        WrittenWithLockFree,
        crate::store::deferred_log::capture::Capturing,
    ) {
        let written = WrittenWithLockFree::default();
        let capturing = crate::store::deferred_log::capture::lines({
            let lock = std::sync::Arc::clone(lock);
            let written = std::rc::Rc::clone(&written);
            move |_, line| {
                let free = lock.try_lock().is_some();
                written.borrow_mut().push((line.to_string(), free));
            }
        });
        (written, capturing)
    }

    /// A panic after the lock is acquired and before there is a guard to
    /// release it: the unwind releases the lock, and the thread is not left
    /// counted as holding a connection, which would keep every later line
    /// of its own from being written.
    #[test]
    fn a_panic_while_the_lock_is_being_taken_leaves_the_thread_holding_nothing() {
        let mutex = std::sync::Arc::new(lock_whose_page_count_can_panic());
        mutex.lock().unwrap().set(true);
        let (written, _capturing) = lines_and_whether_the_lock_was_free(&mutex);

        let taken = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _never = mutex.lock();
        }));
        assert!(taken.is_err(), "taking the lock must panic");

        store_log!(Warn, "after the panic");
        assert_eq!(
            *written.borrow(),
            vec![("after the panic".to_string(), true)],
            "a line made with nothing held is written at once"
        );

        // And the next hold on this thread is an ordinary one.
        let held = mutex.lock().unwrap_or_else(PoisonError::into_inner);
        store_log!(Warn, "under the next hold");
        assert_eq!(written.borrow().len(), 1, "{:?}", written.borrow());
        drop(held);
        assert_eq!(
            written.borrow().last(),
            Some(&("under the next hold".to_string(), true))
        );
    }

    /// A panic in the guard's drop, in the report it makes before the
    /// release: the lock is still released, what the hold logged is written
    /// after that, and the thread holds nothing afterwards, so what it logs
    /// next is written at once.
    #[test]
    fn a_panic_in_the_report_still_releases_the_lock_and_writes_what_the_hold_logged() {
        let mutex = std::sync::Arc::new(lock_whose_page_count_can_panic());
        let (written, _capturing) = lines_and_whether_the_lock_was_free(&mutex);

        let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let held = mutex.lock().unwrap();
            store_log!(Warn, "during the hold");
            // Slow, so the drop reads the page count for its report.
            std::thread::sleep(SLOW_LOCK + Duration::from_millis(50));
            held.set(true);
        }));
        assert!(released.is_err(), "the report must panic");
        assert_eq!(
            *written.borrow(),
            vec![("during the hold".to_string(), true)],
            "the hold's line is written once the lock is free"
        );

        store_log!(Warn, "after the panic");
        assert_eq!(
            written.borrow().last(),
            Some(&("after the panic".to_string(), true)),
            "a line made with nothing held is written at once"
        );
    }

    /// The same panic also leaves the lock naming no holder. Left naming
    /// this thread, it would take the thread's next `lock()` for a second
    /// lock on one thread and panic there, until another thread took it.
    #[test]
    fn a_panic_in_the_report_does_not_leave_the_lock_naming_its_holder() {
        let mutex = lock_whose_page_count_can_panic();
        let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let held = mutex.lock().unwrap();
            std::thread::sleep(SLOW_LOCK + Duration::from_millis(50));
            held.set(true);
        }));
        assert!(released.is_err(), "the report must panic");

        assert!(mutex.holder_location().is_none());
        let held = mutex.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(!held.get());
    }

    #[test]
    fn a_poisoned_lock_still_hands_out_the_value() {
        let mutex = std::sync::Arc::new(TimedMutex::new(7, "test"));
        let poisoner = std::sync::Arc::clone(&mutex);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        match mutex.lock() {
            Ok(_) => panic!("the lock should be poisoned"),
            Err(poison) => assert_eq!(*poison.into_inner(), 7),
        };
    }
}
