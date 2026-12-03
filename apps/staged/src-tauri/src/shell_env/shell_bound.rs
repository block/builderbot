//! A lookup that waits for a capture only so long once its shell is running.
//!
//! [`ShellEnvCache::get`] waits for a capture however long it takes: its
//! time in the slot queue, then up to the capture timeout while its shell
//! runs. A session start used to wait that way, and on 2026-12-02 sessions
//! sat for up to 90 s on shells that were then killed at the timeout, before
//! they started an agent with the fallback env they could have had at once.
//!
//! [`ShellEnvCache::get_within_shell_bound`] bounds the second part. The
//! bound is counted from the moment the capture's shell starts, not from the
//! call:
//!
//! - Time in the queue is charged to nobody. A capture that is queued is
//!   waiting on other directories' shells, which says nothing about how long
//!   this directory's rc files take, and a launch with many cold worktrees
//!   queues every capture for a while.
//! - The bound is the capture's, not the caller's. A caller that joins a
//!   capture whose shell has already run past the bound doesn't wait at all,
//!   so a startup retry, or a second session in the same directory, doesn't
//!   sit out the bound again on the same slow shell.
//!
//! The caller waits as one that is blocked on the capture, so the capture
//! goes to the front tier of the queue (see `capture_slots.rs`). Running out
//! the bound stops only this caller's wait, as dropping the future does: the
//! capture runs on and fills the cache.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use super::{Lookup, ShellEnv, ShellEnvCache};

/// Result of [`ShellEnvCache::get_within_shell_bound`].
#[derive(Debug)]
pub enum ShellBounded {
    /// A fresh snapshot: cached, or captured before the bound ran out.
    Ready(ShellEnv),
    /// The capture's shell had been running for the bound and had not
    /// finished. It keeps going and fills the cache for later callers.
    StillCapturing {
        /// How long the shell had been running when this caller stopped
        /// waiting: the bound, or more for a caller that joined late.
        shell_ran: Duration,
    },
}

impl ShellEnvCache {
    /// [`get`] that stops waiting once the capture's shell has been running
    /// for `bound`.
    ///
    /// A fresh snapshot comes back at once. Otherwise the caller waits on
    /// the env root's capture, joining the one in flight or starting one on
    /// a capture thread: through the slot queue for as long as that takes,
    /// then until the shell has run for `bound`. A capture whose shell is
    /// already past that when the caller joins returns `StillCapturing` at
    /// once.
    ///
    /// Errors are [`get`]'s: a capture that failed, or was killed at the
    /// capture timeout, while the caller waited, and a lookup that fails at
    /// once behind a timed-out mark.
    ///
    /// [`get`]: ShellEnvCache::get
    pub async fn get_within_shell_bound(
        &self,
        working_dir: &Path,
        bound: Duration,
    ) -> io::Result<ShellBounded> {
        let key = self.env_key(working_dir);
        Ok(
            match self.get_within_shell_bound_at_root(&key, bound).await? {
                ShellBounded::Ready(env) => ShellBounded::Ready(env.seen_from(&key, working_dir)),
                still_capturing => still_capturing,
            },
        )
    }

    async fn get_within_shell_bound_at_root(
        &self,
        key: &Path,
        bound: Duration,
    ) -> io::Result<ShellBounded> {
        loop {
            let handle = match self.lookup_or_start(key) {
                Lookup::Ready(env) => return Ok(ShellBounded::Ready(env)),
                Lookup::InFlight(handle) => handle,
                Lookup::Start(job) => job.spawn()?,
                Lookup::TimedOut(timed_out) => return Err(timed_out.into()),
            };
            // Blocked on the capture for as long as it is queued.
            let _waiter = handle.promise.register_unbounded_waiter(&self.slots);
            let mut shell_started = handle.promise.shell_started.subscribe();
            let bound_ran_out = async move {
                let started: Instant = loop {
                    let started = *shell_started.borrow_and_update();
                    if let Some(started) = started {
                        break started;
                    }
                    if shell_started.changed().await.is_err() {
                        // No shell will start. The result channel says why.
                        std::future::pending::<()>().await;
                    }
                };
                tokio::time::sleep(bound.saturating_sub(started.elapsed())).await;
                started
            };
            tokio::pin!(bound_ran_out);

            let mut result = handle.async_rx;
            while result.borrow().is_none() {
                tokio::select! {
                    // A capture that finished as the bound ran out counts.
                    biased;
                    changed = result.changed() => {
                        if changed.is_err() {
                            // Sender dropped without delivering — re-check.
                            break;
                        }
                    }
                    started = &mut bound_ran_out => {
                        return Ok(ShellBounded::StillCapturing {
                            shell_ran: started.elapsed(),
                        });
                    }
                }
            }
            let final_value = result.borrow().clone();
            if let Some(result) = final_value {
                return result.map(ShellBounded::Ready).map_err(io::Error::from);
            }
            // The capture died without publishing — retry.
        }
    }
}
