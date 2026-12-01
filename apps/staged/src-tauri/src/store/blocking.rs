//! Store work, off the runtime's workers.
//!
//! A store call is synchronous: it waits for a connection, then for SQLite
//! and the disk. Made inline in an async task it parks a runtime worker for
//! as long as that takes, and a parked worker polls no timers, sockets or
//! other tasks. On a starved machine one poll held its worker for most of a
//! minute, which is why a late tick read as a wake from sleep.
//!
//! So async code hands its store work to the blocking pool through one of
//! the two helpers here, which differ only in the lane the reads take
//! ([`super::read_lane`]):
//!
//! - [`store_blocking`] for work somebody is waiting on: a command, a
//!   stream a window is showing.
//! - [`store_blocking_background`] for work nobody is waiting on: a sweep or
//!   poll on a timer. Its reads run inside [`background_reads`], so they
//!   leave readers free for the first kind.
//!
//! The work runs to its end on one thread, which is what lets the
//! background helper cover all of it: the lane is marked on the thread, and
//! an async task can resume on another.

use tokio::task::JoinError;

use super::read_lane::background_reads;

/// Run `work` on the blocking pool and wait for it, with its store reads in
/// the foreground lane.
///
/// The error is the work panicking, or the runtime shutting down before it
/// started.
pub async fn store_blocking<T, F>(work: F) -> Result<T, JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    // The runtime polling this future, so a test's own runtime runs the
    // work (and a paused clock waits for it). Tauri's otherwise: the future
    // is being driven by something that is not Tokio.
    let runtime = tokio::runtime::Handle::try_current()
        .unwrap_or_else(|_| tauri::async_runtime::handle().inner().clone());
    runtime.spawn_blocking(work).await
}

/// As [`store_blocking`], with every store read `work` makes in the
/// background lane. For work no person is waiting on.
///
/// The lane covers what `work` runs on its own thread: a task or thread it
/// spawns is in the foreground lane again.
pub async fn store_blocking_background<T, F>(work: F) -> Result<T, JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    store_blocking(move || background_reads(work)).await
}

#[cfg(test)]
mod tests {
    use super::super::diagnostics::thread::{self, ThreadKind};
    use super::super::read_lane::ReadLane;
    use super::*;
    use std::future::Future;

    /// Where a piece of work found itself running.
    fn here() -> (ThreadKind, ReadLane) {
        (thread::kind(), ReadLane::current())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_work_runs_on_the_blocking_pool_in_the_foreground_lane() {
        assert_eq!(thread::kind(), ThreadKind::AsyncTask);
        assert_eq!(
            store_blocking(here).await.unwrap(),
            (ThreadKind::BlockingPool, ReadLane::Foreground)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_work_runs_on_the_blocking_pool_in_the_background_lane() {
        assert_eq!(
            store_blocking_background(here).await.unwrap(),
            (ThreadKind::BlockingPool, ReadLane::Background)
        );
        // The pool reuses its threads: the next piece of work on one must
        // not inherit the lane.
        for _ in 0..8 {
            assert_eq!(store_blocking(here).await.unwrap().1, ReadLane::Foreground);
        }
    }

    #[tokio::test]
    async fn work_that_panics_is_an_error_and_not_a_panic_in_the_caller() {
        let failed = store_blocking_background(|| -> u8 { panic!("the work failed") }).await;
        assert!(failed.unwrap_err().is_panic());
    }

    /// A future driven by something other than Tokio still gets its work
    /// run: on Tauri's runtime.
    #[test]
    fn a_future_polled_outside_tokio_runs_its_work_on_tauris_runtime() {
        struct NoWake(std::thread::Thread);
        impl std::task::Wake for NoWake {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = std::task::Waker::from(std::sync::Arc::new(NoWake(std::thread::current())));
        let mut cx = std::task::Context::from_waker(&waker);
        let mut work = std::pin::pin!(store_blocking(here));
        let ran = loop {
            match work.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(ran) => break ran,
                std::task::Poll::Pending => std::thread::park(),
            }
        };
        assert_eq!(
            ran.unwrap(),
            (ThreadKind::BlockingPool, ReadLane::Foreground)
        );
    }
}
