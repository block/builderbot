//! Removing the image files a delete left unused, off the deleting thread.
//!
//! Deleting a session, a branch or a project takes `tool_images` rows with
//! it by cascade, and the files only those rows named are then unused. To
//! find them a sweep lists the whole image directory and reads every hash
//! the table names ([`Store::remove_unreferenced_tool_images`]), which on a
//! long-used store is thousands of directory entries. The delete is often a
//! person's, made from the UI, and often one of several in a loop, so it
//! does not do that itself.
//!
//! A delete that took rows asks for a sweep and returns. The sweep runs on
//! a thread started for it, with its reads in the background lane. Requests
//! made while one runs are folded together: however many arrive, one more
//! sweep follows the one in hand, since that one may have listed the
//! directory before a later delete landed. The thread ends when no request
//! is left, so a store that deletes nothing has no such thread.
//!
//! Nothing is lost if the app quits first: an unused file is what the sweep
//! at the next launch removes.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use super::read_lane::background_reads;
use super::Store;

/// Whether a sweep is wanted and whether a thread is running them.
#[derive(Default)]
pub(super) struct ImageSweep {
    state: Mutex<State>,
    /// Signalled, under `state`, when the running thread ends.
    idle: Condvar,
}

#[derive(Default)]
struct State {
    /// A delete has landed that no sweep has started after.
    wanted: bool,
    /// A thread is in [`ImageSweep::run`], or about to be.
    running: bool,
}

impl ImageSweep {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ask for a sweep. `true` if no thread is running them: the caller
    /// must then call [`Self::run`] on one, or [`Self::abandon`].
    fn request(&self) -> bool {
        let mut state = self.lock();
        state.wanted = true;
        !std::mem::replace(&mut state.running, true)
    }

    /// Call `sweep` until no request is left, then mark the run over. A
    /// request made during a sweep gets another after it.
    fn run(&self, mut sweep: impl FnMut()) {
        loop {
            {
                let mut state = self.lock();
                if !state.wanted {
                    state.running = false;
                    self.idle.notify_all();
                    return;
                }
                state.wanted = false;
            }
            if catch_unwind(AssertUnwindSafe(&mut sweep)).is_err() {
                log::error!("The sweep for unused tool image files panicked");
            }
        }
    }

    /// Give up the run [`Self::request`] handed out, with its request.
    fn abandon(&self) {
        let mut state = self.lock();
        state.wanted = false;
        state.running = false;
        self.idle.notify_all();
    }

    /// Wait until no sweep is running or wanted.
    #[cfg(test)]
    fn wait_idle(&self) {
        let mut state = self.lock();
        while state.running {
            state = self
                .idle
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Store {
    /// Have the image files a delete left unused removed, for a delete that
    /// took `tool_images` rows with it. It returns at once: the sweep runs
    /// on another thread (see the module docs). A sweep that fails is
    /// logged, and the files wait for the next one.
    pub(super) fn remove_tool_images_after_delete(&self) {
        if self.tool_image_dir.is_none() || !self.image_sweep.request() {
            return;
        }
        let store = self.view(false);
        let started = std::thread::Builder::new()
            .name("tool-image-sweep".to_string())
            .spawn(move || {
                store.image_sweep.run(|| {
                    if let Err(e) = background_reads(|| store.remove_unreferenced_tool_images()) {
                        log::warn!(
                            "Couldn't remove the tool image files a delete left unused: {e}"
                        );
                    }
                });
            });
        if let Err(e) = started {
            self.image_sweep.abandon();
            log::warn!(
                "Couldn't start the sweep for tool image files a delete left unused; the next \
                 launch removes them: {e}"
            );
        }
    }

    /// Wait for the sweeps deletes have asked for to end.
    #[cfg(test)]
    pub(super) fn wait_for_tool_image_sweep(&self) {
        self.image_sweep.wait_idle();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    use super::*;

    /// Deletes in a loop ask once each. One thread runs, and the requests
    /// that arrive during a sweep cost one more sweep between them.
    #[test]
    fn requests_made_during_a_sweep_are_folded_into_one_more() {
        let sweep = ImageSweep::default();
        let sweeps = AtomicUsize::new(0);
        let (started, first_started) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();

        assert!(sweep.request(), "the first request starts the run");
        let (sweep, sweeps) = (&sweep, &sweeps);
        std::thread::scope(|scope| {
            let run = scope.spawn(move || {
                sweep.run(|| {
                    if sweeps.fetch_add(1, Ordering::SeqCst) == 0 {
                        started.send(()).unwrap();
                        released.recv().unwrap();
                    }
                });
            });
            first_started.recv().unwrap();
            for _ in 0..3 {
                assert!(!sweep.request(), "a run is under way");
            }
            release.send(()).unwrap();
            run.join().unwrap();
        });
        assert_eq!(sweeps.load(Ordering::SeqCst), 2);

        sweep.wait_idle();
        assert!(
            sweep.request(),
            "the run ended, so the next request starts one"
        );
        sweep.abandon();
        assert!(
            sweep.request(),
            "an abandoned run leaves the next free to start"
        );
    }

    /// A sweep that panics does not leave the run marked as under way,
    /// which would turn every later request away.
    #[test]
    fn a_sweep_that_panics_ends_its_run() {
        let sweep = ImageSweep::default();
        assert!(sweep.request());
        sweep.run(|| panic!("the sweep failed"));
        assert!(sweep.request());
    }
}
