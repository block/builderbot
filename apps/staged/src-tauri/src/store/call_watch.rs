//! Where a store's calls ran, for tests of code that must keep them off
//! the runtime's workers or in the background lane.
//!
//! A slow store report says which thread a call was made on and, by the
//! wait it names, which lane a read was in. This records the same two
//! facts for every call while a test is watching, slow or not: each time
//! a connection is taken, the store method's call site (as a report prints
//! it), what kind of thread took it and the lane that thread's reads were
//! in. The code under test is left as it is; nothing is recorded, and the
//! thread is not asked what it is, unless a test is watching.

use std::panic::Location;
use std::sync::{Arc, Mutex, PoisonError};

use super::diagnostics::thread::{self, ThreadKind};
use super::read_lane::ReadLane;

/// One store call a test watched: a connection being taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WatchedCall {
    /// The store method's call site, as a slow report names it:
    /// `src/store/projects.rs:52:25`.
    pub(crate) at: String,
    /// The write connection was taken, not a reader.
    pub(crate) write: bool,
    /// Made inside an async task: on a runtime worker, or on a thread
    /// driving a runtime with `block_on`.
    pub(crate) in_async_task: bool,
    /// Made on the runtime's blocking pool.
    pub(crate) on_blocking_pool: bool,
    /// A read in the background lane; for a write, which has no lane,
    /// whether the calling thread's reads were in it.
    pub(crate) background_lane: bool,
}

/// The calls made on a store's connections while a test watches.
#[derive(Default)]
pub(super) struct CallWatch {
    /// `None` while nobody is watching.
    seen: Mutex<Option<Vec<WatchedCall>>>,
}

impl CallWatch {
    /// A reader is about to be taken, in `lane`, for the store method at
    /// `caller`.
    pub(super) fn note_read(&self, caller: &'static Location<'static>, lane: ReadLane) {
        self.note(caller, false, lane);
    }

    /// The write connection is about to be taken for the store method at
    /// `caller`.
    pub(super) fn note_write(&self, caller: &'static Location<'static>) {
        self.note(caller, true, ReadLane::current());
    }

    fn note(&self, caller: &'static Location<'static>, write: bool, lane: ReadLane) {
        let watching = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if !watching {
            return;
        }
        // Asked with the list unlocked: it polls the thread's task budget.
        let kind = thread::kind();
        let call = WatchedCall {
            at: caller.to_string(),
            write,
            in_async_task: kind == ThreadKind::AsyncTask,
            on_blocking_pool: kind == ThreadKind::BlockingPool,
            background_lane: lane == ReadLane::Background,
        };
        if let Some(seen) = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            seen.push(call);
        }
    }
}

/// A test's watch on a store's calls, from [`super::Store::watch_calls`]
/// until it is dropped.
pub(crate) struct CallWatcher {
    watch: Arc<CallWatch>,
}

impl CallWatcher {
    pub(super) fn start(watch: Arc<CallWatch>) -> Self {
        let mut seen = watch.seen.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            seen.is_none(),
            "the store's calls are already being watched"
        );
        *seen = Some(Vec::new());
        drop(seen);
        Self { watch }
    }

    /// The calls made since the watch began or this was last asked, oldest
    /// first.
    pub(crate) fn calls(&self) -> Vec<WatchedCall> {
        self.watch
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }
}

impl Drop for CallWatcher {
    fn drop(&mut self) {
        *self
            .watch
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// Panics unless `calls` has a call in it and every one was made on the
/// blocking pool, in the background lane or out of it as `background`
/// says. `what` names the work that made them.
pub(crate) fn assert_offloaded(calls: &[WatchedCall], background: bool, what: &str) {
    assert!(!calls.is_empty(), "{what} made no store call");
    for call in calls {
        assert!(
            call.on_blocking_pool && !call.in_async_task,
            "{what} made a store call off the blocking pool: {call:?}"
        );
        assert_eq!(
            call.background_lane, background,
            "{what} made a store call in the wrong lane: {call:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::{store_blocking, store_blocking_background, Project, Store};
    use super::*;

    /// The three places a store call can be made from are told apart, and
    /// a write from a read.
    #[tokio::test]
    async fn a_call_is_recorded_with_its_thread_and_lane() {
        let store = Arc::new(Store::in_memory().unwrap());
        let watcher = store.watch_calls();

        // Inline in the test's task, as an `async fn` that calls the store
        // in its own body does.
        store.list_projects().unwrap();
        let inline = watcher.calls();
        assert!(!inline.is_empty());
        for call in &inline {
            assert!(call.in_async_task && !call.on_blocking_pool, "{call:?}");
            assert!(!call.write && !call.background_lane, "{call:?}");
            assert!(call.at.contains("store/projects.rs"), "{call:?}");
        }

        let handed = Arc::clone(&store);
        store_blocking(move || handed.list_projects().unwrap())
            .await
            .unwrap();
        let foreground = watcher.calls();
        assert_offloaded(&foreground, false, "a foreground handoff");
        assert!(foreground.iter().all(|call| !call.write), "{foreground:?}");

        let handed = Arc::clone(&store);
        store_blocking_background(move || handed.list_projects().unwrap())
            .await
            .unwrap();
        assert_offloaded(&watcher.calls(), true, "a background handoff");

        let handed = Arc::clone(&store);
        store_blocking_background(move || {
            handed
                .create_project(&Project::new("owner/widgets"))
                .unwrap()
        })
        .await
        .unwrap();
        let write = watcher.calls();
        assert_offloaded(&write, true, "a background write");
        assert!(write.iter().any(|call| call.write), "{write:?}");
    }

    /// Calls are recorded only between a watch starting and its end, and
    /// asking for them takes them.
    #[tokio::test]
    async fn calls_are_recorded_only_while_a_test_watches() {
        let store = Store::in_memory().unwrap();
        store.list_projects().unwrap();

        let watcher = store.watch_calls();
        assert_eq!(watcher.calls(), vec![]);
        store.list_projects().unwrap();
        assert!(!watcher.calls().is_empty());
        assert_eq!(watcher.calls(), vec![], "asking takes the calls");
        drop(watcher);

        store.list_projects().unwrap();
        assert_eq!(store.watch_calls().calls(), vec![]);
    }
}
