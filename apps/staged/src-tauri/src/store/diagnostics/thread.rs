//! The calling thread: its CPU time, and what kind of thread it is.
//!
//! The kind matters because a store call blocks. On the blocking pool or a
//! thread of its own that costs nothing else; inside an async task it stops
//! a runtime thread from running every other task queued on it. Tokio names
//! its worker and blocking-pool threads alike, so the name cannot tell them
//! apart, and a thread changes roles anyway. [`kind`] asks what the thread
//! is doing right now instead.

use std::fmt;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

/// CPU time the calling thread has used since it started. `None` where the
/// platform has no per-thread clock.
///
/// One system call (well under a microsecond on macOS), so it is cheap
/// enough to read on every lock acquisition.
pub(in crate::store) fn cpu_time() -> Option<Duration> {
    #[cfg(unix)]
    {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: an out-pointer to a local `timespec`.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
        if rc != 0 {
            return None;
        }
        let secs = u64::try_from(time.tv_sec).ok()?;
        let nanos = u32::try_from(time.tv_nsec).ok()?;
        Some(Duration::new(secs, nanos))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// What the calling thread is, as far as a blocking call on it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::store) enum ThreadKind {
    /// Running an async task: a runtime worker, or a thread driving a
    /// runtime with `block_on` (a session thread). Blocking here holds up
    /// the runtime's other tasks.
    AsyncTask,
    /// Inside a runtime but not in an async task: a `spawn_blocking`
    /// closure (or a thread that entered a runtime's context by hand).
    BlockingPool,
    /// No runtime: the main thread, the store's writer thread, a plain
    /// spawned thread.
    Plain,
}

impl fmt::Display for ThreadKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AsyncTask => "in an async task",
            Self::BlockingPool => "blocking pool",
            Self::Plain => "not a runtime thread",
        })
    }
}

/// A waker that wakes nothing: the probe below polls with it and has
/// nothing to be woken for.
struct NoWake;

impl Wake for NoWake {
    fn wake(self: Arc<Self>) {}
}

/// More tries than any task budget: Tokio starts a task's poll with 128.
const BUDGET_PROBE_LIMIT: usize = 1024;

/// Whether the calling thread is inside a Tokio task's poll.
///
/// Tokio has no call that says so. What it does have is the cooperative
/// budget: a task being polled has a limited one, and code outside a task
/// (a blocking-pool closure, a plain thread) an unlimited one.
/// `poll_proceed` spends one unit and, only when the budget is limited and
/// spent, answers `Pending`. So this spends units until it sees `Pending`
/// or gives up, then hands every unit back: each guard restores the budget
/// it found when dropped, so dropping them newest first ends at the
/// original. The task's budget is left as it was.
///
/// A future wrapped in `tokio::task::unconstrained` reads as not in a task;
/// nothing in the app uses it. The tests below pin the behaviour this
/// relies on to each kind of thread.
fn in_async_task() -> bool {
    let waker = Waker::from(Arc::new(NoWake));
    let mut cx = Context::from_waker(&waker);
    let mut spent = Vec::new();
    let limited = loop {
        if spent.len() >= BUDGET_PROBE_LIMIT {
            break false;
        }
        match tokio::task::coop::poll_proceed(&mut cx) {
            Poll::Ready(unit) => spent.push(unit),
            Poll::Pending => break true,
        }
    };
    while let Some(unit) = spent.pop() {
        drop(unit);
    }
    limited
}

/// What kind of thread the caller is on right now. Not for a fast path: up
/// to [`BUDGET_PROBE_LIMIT`] thread-local updates.
pub(in crate::store) fn kind() -> ThreadKind {
    if in_async_task() {
        ThreadKind::AsyncTask
    } else if tokio::runtime::Handle::try_current().is_ok() {
        ThreadKind::BlockingPool
    } else {
        ThreadKind::Plain
    }
}

/// The calling thread for a report: "tokio-runtime-worker (ThreadId(12), in
/// an async task)".
pub(in crate::store) fn describe_current() -> String {
    let thread = std::thread::current();
    format!(
        "{} ({:?}, {})",
        thread.name().unwrap_or("unnamed"),
        thread.id(),
        kind()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_thread_is_not_a_runtime_thread() {
        assert_eq!(kind(), ThreadKind::Plain);
    }

    #[test]
    fn a_multi_thread_runtime_tells_tasks_from_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        let (spawned, blocking, driving) = runtime.block_on(async {
            let spawned = tokio::spawn(async { kind() }).await.unwrap();
            let blocking = tokio::task::spawn_blocking(kind).await.unwrap();
            (spawned, blocking, kind())
        });
        assert_eq!(spawned, ThreadKind::AsyncTask, "a task on a worker");
        assert_eq!(blocking, ThreadKind::BlockingPool);
        assert_eq!(driving, ThreadKind::AsyncTask, "the thread in block_on");
    }

    /// A session thread drives a current-thread runtime: its store calls
    /// are in an async task too.
    #[test]
    fn a_current_thread_runtime_is_an_async_task() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert_eq!(runtime.block_on(async { kind() }), ThreadKind::AsyncTask);
        // Entered by hand, with no task being polled.
        let _entered = runtime.enter();
        assert_eq!(kind(), ThreadKind::BlockingPool);
    }

    /// The probe hands back what it spent: a task that asks many times
    /// still has its budget, so it is not forced to yield by the asking.
    #[test]
    fn asking_leaves_the_tasks_budget_alone() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            for _ in 0..1000 {
                assert_eq!(kind(), ThreadKind::AsyncTask);
            }
            assert!(tokio::task::coop::has_budget_remaining());
            // And a task that has spent its budget is still seen as one.
            while tokio::task::coop::has_budget_remaining() {
                let waker = Waker::from(Arc::new(NoWake));
                let mut cx = Context::from_waker(&waker);
                if let Poll::Ready(unit) = tokio::task::coop::poll_proceed(&mut cx) {
                    unit.made_progress();
                }
            }
            assert_eq!(kind(), ThreadKind::AsyncTask);
            assert!(!tokio::task::coop::has_budget_remaining());
        });
    }

    #[cfg(unix)]
    #[test]
    fn thread_cpu_time_only_goes_up() {
        let before = cpu_time().expect("a per-thread clock");
        let mut n: u64 = 0;
        for i in 0..2_000_000u64 {
            n = std::hint::black_box(n.wrapping_add(i));
        }
        let after = cpu_time().expect("a per-thread clock");
        assert!(after > before, "{before:?} then {after:?}");
    }
}
