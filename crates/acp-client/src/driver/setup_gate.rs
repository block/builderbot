//! Admission control for local agent launches: at most a few sessions are
//! between spawning their agent and finishing session setup at a time, and
//! the rest wait their turn before spawning anything.
//!
//! Every run has its own thread and runtime, and nothing used to stop any
//! number of them from starting an agent at once. On a machine that is
//! already saturated that is the worst time to start many: each agent takes
//! longer to answer `initialize` the more of them start beside it, and each
//! has only its setup steps' deadlines ([`super::ACP_SETUP_STEP_TIMEOUT`]) to
//! do it in. A launch held back here costs it nothing: those deadlines are
//! counted from when setup begins, which is after the spawn, which is after
//! admission.
//!
//! A [`SetupSlot`] is held from before the spawn until setup ends, however it
//! ends: completed, failed, timed out, cancelled, or the connection gone
//! under it. The turn that follows holds nothing.
//!
//! Only local launches are admitted through the gate. A remote session's
//! agent starts on its workstation, so it adds nothing to this machine's
//! load, and a reattach must not wait behind local launches while its turn's
//! output streams by.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tokio_util::sync::CancellationToken;

/// How many local sessions may be between spawn and the end of setup at once
/// in this process (see [`SetupGate::shared`]).
pub(super) const ACP_CONCURRENT_SETUP_LIMIT: usize = 3;

/// Limits how many sessions set up at once; see the module docs.
///
/// Admission is first come, first served, and works across threads and
/// runtimes: each run waits on its own.
#[derive(Debug)]
pub struct SetupGate {
    semaphore: Arc<Semaphore>,
    limit: usize,
    /// Sessions waiting in [`Self::admit`], for the log and for tests.
    waiting: AtomicUsize,
}

impl SetupGate {
    /// A gate of its own, admitting `limit` setups at a time (at least one).
    /// For tests and harnesses; drivers otherwise share [`Self::shared`].
    pub fn new(limit: usize) -> Arc<Self> {
        let limit = limit.max(1);
        Arc::new(Self {
            semaphore: Arc::new(Semaphore::new(limit)),
            limit,
            waiting: AtomicUsize::new(0),
        })
    }

    /// The process's one gate, which every driver uses unless given another
    /// ([`super::AcpDriver::with_setup_gate`]).
    pub fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<SetupGate>> = OnceLock::new();
        Arc::clone(SHARED.get_or_init(|| Self::new(ACP_CONCURRENT_SETUP_LIMIT)))
    }

    /// The gate a new driver starts with: [`Self::shared`].
    ///
    /// This crate's own tests get a gate per driver instead. They run in one
    /// process, in parallel, and many leave an agent hanging in setup on
    /// purpose; sharing a gate would have those hold up unrelated tests.
    pub(super) fn for_new_driver() -> Arc<Self> {
        if cfg!(test) {
            Self::new(ACP_CONCURRENT_SETUP_LIMIT)
        } else {
            Self::shared()
        }
    }

    /// How many setups the gate admits at a time.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// How many admitted setups have not ended yet.
    pub fn in_setup(&self) -> usize {
        self.limit - self.semaphore.available_permits()
    }

    /// How many sessions are waiting to be admitted.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }

    /// Wait for a setup slot for `session_id`.
    ///
    /// `None` when `cancel` fires first, a cancel already in before the call
    /// included: the session was stopped before it launched anything, and it
    /// is no longer in the queue.
    pub(super) async fn admit(
        self: &Arc<Self>,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Option<SetupSlot> {
        if cancel.is_cancelled() {
            return None;
        }
        let permit = match Arc::clone(&self.semaphore).try_acquire_owned() {
            Ok(permit) => permit,
            Err(TryAcquireError::NoPermits) => self.wait_for_slot(session_id, cancel).await?,
            Err(TryAcquireError::Closed) => unreachable!("the setup gate is never closed"),
        };
        Some(SetupSlot { _permit: permit })
    }

    async fn wait_for_slot(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Option<OwnedSemaphorePermit> {
        let ahead = self.waiting.fetch_add(1, Ordering::Relaxed);
        // Leaves the count right however the wait ends, a dropped one too.
        let _waiting = Waiting(&self.waiting);
        log::info!(
            "ACP session {session_id}: waiting to launch its agent: {} sessions are setting up \
             (the limit) and {ahead} are waiting ahead of it",
            self.limit
        );
        let waiting_since = Instant::now();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                log::info!(
                    "ACP session {session_id}: stopped after waiting {:.1}s to launch its agent",
                    waiting_since.elapsed().as_secs_f64()
                );
                None
            }
            permit = Arc::clone(&self.semaphore).acquire_owned() => {
                log::info!(
                    "ACP session {session_id}: launching its agent after waiting {:.1}s for a \
                     setup slot",
                    waiting_since.elapsed().as_secs_f64()
                );
                Some(permit.expect("the setup gate is never closed"))
            }
        }
    }
}

/// One waiter in [`SetupGate::waiting`], counted out when dropped.
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One admitted setup's place in its [`SetupGate`], given back when dropped.
#[derive(Debug)]
pub(super) struct SetupSlot {
    _permit: OwnedSemaphorePermit,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Poll `future` once, expecting it not to be ready.
    async fn assert_pending<T>(future: &mut (impl std::future::Future<Output = T> + Unpin)) {
        tokio::select! {
            biased;
            _ = future => panic!("expected the admission to wait"),
            _ = tokio::task::yield_now() => {}
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn admits_up_to_the_limit_and_holds_the_rest_until_a_slot_is_dropped() {
        let gate = SetupGate::new(2);
        let cancel = CancellationToken::new();
        let first = gate.admit("a", &cancel).await.expect("first slot");
        let _second = gate.admit("b", &cancel).await.expect("second slot");
        assert_eq!((gate.in_setup(), gate.waiting()), (2, 0));

        let third = gate.admit("c", &cancel);
        tokio::pin!(third);
        assert_pending(&mut third).await;
        assert_eq!((gate.in_setup(), gate.waiting()), (2, 1));

        drop(first);
        let third = tokio::time::timeout(Duration::from_secs(5), third)
            .await
            .expect("a dropped slot admits the waiter");
        assert!(third.is_some());
        assert_eq!((gate.in_setup(), gate.waiting()), (2, 0));

        drop(third);
        assert_eq!(gate.in_setup(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn admits_waiters_in_the_order_they_arrived() {
        let gate = SetupGate::new(1);
        let cancel = CancellationToken::new();
        let held = gate.admit("held", &cancel).await.expect("the only slot");

        let earlier = gate.admit("earlier", &cancel);
        let later = gate.admit("later", &cancel);
        tokio::pin!(earlier, later);
        assert_pending(&mut earlier).await;
        assert_pending(&mut later).await;
        assert_eq!(gate.waiting(), 2);

        drop(held);
        // `later` is polled first and still does not get the slot.
        assert_pending(&mut later).await;
        let earlier = earlier.await.expect("first in line");
        assert_pending(&mut later).await;
        drop(earlier);
        assert!(later.await.is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_cancelled_wait_ends_at_once_and_leaves_the_queue() {
        let gate = SetupGate::new(1);
        let held = gate
            .admit("held", &CancellationToken::new())
            .await
            .expect("the only slot");

        let (cancel, never) = (CancellationToken::new(), CancellationToken::new());
        let stopped = gate.admit("stopped", &cancel);
        let behind = gate.admit("behind", &never);
        tokio::pin!(stopped, behind);
        assert_pending(&mut stopped).await;
        assert_pending(&mut behind).await;

        cancel.cancel();
        assert!(stopped.await.is_none(), "the slot is still held");
        assert_eq!((gate.in_setup(), gate.waiting()), (1, 1));

        // The cancelled waiter's place in line went with it: the freed slot
        // goes to the session behind it, not to nobody.
        drop(held);
        assert!(behind.await.is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_session_already_stopped_is_not_admitted_to_a_free_gate() {
        let gate = SetupGate::new(1);
        let cancel = CancellationToken::new();
        cancel.cancel();

        assert!(gate.admit("stopped", &cancel).await.is_none());
        assert_eq!((gate.in_setup(), gate.waiting()), (0, 0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_abandoned_wait_is_counted_out() {
        let gate = SetupGate::new(1);
        let cancel = CancellationToken::new();
        let _held = gate.admit("held", &cancel).await.expect("the only slot");
        {
            let abandoned = gate.admit("abandoned", &cancel);
            tokio::pin!(abandoned);
            assert_pending(&mut abandoned).await;
            assert_eq!(gate.waiting(), 1);
        }
        assert_eq!(gate.waiting(), 0);
    }

    /// Runs wait on their own threads and runtimes, as session runs do.
    #[test]
    fn a_slot_freed_on_one_runtime_admits_a_waiter_on_another() {
        let gate = SetupGate::new(1);
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("runtime")
        };
        let held = runtime()
            .block_on(gate.admit("held", &CancellationToken::new()))
            .expect("the only slot");

        let waiter_gate = Arc::clone(&gate);
        let waiter = std::thread::spawn(move || {
            runtime().block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    waiter_gate.admit("waiter", &CancellationToken::new()),
                )
                .await
                .expect("admitted once the slot is freed")
                .is_some()
            })
        });
        while gate.waiting() == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(held);

        assert!(waiter.join().expect("the waiter's thread"));
        assert_eq!(gate.in_setup(), 0);
    }
}
