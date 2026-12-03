//! A hold on the process activity that is on or off, for a condition that
//! is read rather than entered and left.
//!
//! A counted hold ([`ActivityGuard`]) suits something with a beginning and
//! an end in this process: a session's registry entry, an open socket. An
//! armed wake-up is not like that. It is a row in the store, which may have
//! been there since before this launch and may be removed by any of several
//! paths, another Staged process among them. What this process can do is
//! read whether any exist, so the hold follows the reading.

use std::sync::{Mutex, MutexGuard};

use super::{ActivityBackend, ActivityGuard, ActivityRefcount, HoldReason};

struct State<'a, B: ActivityBackend> {
    guard: Option<ActivityGuard<'a, B>>,
    /// How many times the latch has been raised, which is what tells
    /// [`ActivityLatch::settle`] that a reading is older than a raise.
    raises: u64,
}

/// One hold on an [`ActivityRefcount`], taken and let go by level.
pub(crate) struct ActivityLatch<'a, B: ActivityBackend> {
    refcount: &'a ActivityRefcount<B>,
    reason: HoldReason,
    state: Mutex<State<'a, B>>,
}

/// The latch as it stood when [`ActivityLatch::observe`] was called.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Observed(u64);

impl<'a, B: ActivityBackend> ActivityLatch<'a, B> {
    pub(crate) const fn new(refcount: &'a ActivityRefcount<B>, reason: HoldReason) -> Self {
        Self {
            refcount,
            reason,
            state: Mutex::new(State {
                guard: None,
                raises: 0,
            }),
        }
    }

    /// The condition holds as of now: take the hold, if it is not already
    /// taken. For the caller that made the condition true and so knows it
    /// without reading anything.
    pub(crate) fn raise(&self) {
        let mut state = self.lock();
        state.raises += 1;
        self.hold(&mut state);
    }

    /// Take a reading to give back to [`settle`](Self::settle). Call it
    /// before reading whatever says whether the condition holds.
    pub(crate) fn observe(&self) -> Observed {
        Observed(self.lock().raises)
    }

    /// Bring the hold in line with what was read after `observed` was taken:
    /// held if the condition `holds`, let go if it does not.
    ///
    /// Letting go is skipped when the latch has been raised since `observed`.
    /// Whoever raised it made the condition true after, or while, the
    /// reading was taken, so the reading cannot speak for it; a later one
    /// will.
    pub(crate) fn settle(&self, observed: Observed, holds: bool) {
        let mut state = self.lock();
        if holds {
            self.hold(&mut state);
        } else if state.raises == observed.0 {
            state.guard = None;
        }
    }

    fn hold(&self, state: &mut State<'a, B>) {
        if state.guard.is_none() {
            state.guard = Some(self.refcount.acquire(self.reason));
        }
    }

    /// Never panics, as [`ActivityRefcount`]'s lock does not: the state is
    /// two plain fields, right whatever a panicking holder was doing.
    fn lock(&self) -> MutexGuard<'_, State<'a, B>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    pub(super) fn is_held(&self) -> bool {
        self.lock().guard.is_some()
    }
}
