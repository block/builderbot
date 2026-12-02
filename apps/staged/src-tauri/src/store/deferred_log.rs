//! Log lines from store code, never written while a connection is held.
//!
//! A log call can block: the logger writes each line to the log file on the
//! calling thread, behind any other thread that is logging. A call made
//! with a store connection held keeps the connection for all of that time.
//! One did, when the logger also wrote to stdout on the calling thread (see
//! `crate::app_log`) and the terminal had stopped reading: the
//! slow-checkpoint warning, logged from inside the commit, held the write
//! connection for 20 minutes while every other write waited.
//!
//! So store code that can run under a connection logs through
//! [`store_log!`] and not `log::warn!` and its kin. With no connection held
//! on the calling thread the line goes to the logger at once. With one
//! held it is kept on the thread and written when the thread lets go of
//! its last connection, after the release (the drop of its last [`Hold`],
//! which the lock keeps beside what it guards). Lines keep the order they
//! were made in.
//!
//! "Held" is per thread: a lock guard cannot change threads, so the thread
//! that took a connection is the one that releases it, and a count of the
//! guards a thread has is exact. The count changes only as a [`Hold`] is
//! made and dropped, so it comes down however the hold ends, a panic
//! included, and cannot be left too high. A thread holding two connections
//! (a reader taken inside a write, which is a mistake but not a fatal one)
//! writes nothing until both are released.
//!
//! The logger stamps a line with the time it is written, which for a line
//! kept here is the release and not the moment it describes. One written
//! [`WORTH_SAYING_LATE`] or more after it was made ends with how long
//! after, so it is not read as something that happened at the release.
//!
//! What a hold can queue is bounded by what it does: a line per checkpoint
//! or per failed row. A line is lost only if its thread never releases the
//! connection.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::marker::PhantomData;
use std::time::{Duration, Instant};

use log::Level;

/// A kept line written at least this long after it was made says so. The
/// log's timestamps are to the second, so under this the line's own stamp
/// is already right to within what it shows, and the line reads exactly as
/// it would have with nothing held.
const WORTH_SAYING_LATE: Duration = Duration::from_secs(1);

/// A line made while a connection was held.
struct Line {
    level: Level,
    /// The module that logged it, as `log::warn!` would record it.
    target: &'static str,
    message: String,
    /// When it was made.
    made: Instant,
}

impl Line {
    /// The line as it is written at `written`: the message, and how long
    /// ago it was made if that is long enough to say.
    fn text(&self, written: Instant) -> String {
        let late = written.saturating_duration_since(self.made);
        if late < WORTH_SAYING_LATE {
            return self.message.clone();
        }
        format!(
            "{} (logged {:.1}s after it happened, once the store connection was released)",
            self.message,
            late.as_secs_f64()
        )
    }
}

thread_local! {
    /// How many store connections the calling thread holds.
    static HELD: Cell<usize> = const { Cell::new(0) };
    /// The lines waiting for the thread to release them.
    static PENDING: RefCell<Vec<Line>> = const { RefCell::new(Vec::new()) };
}

/// `log::log!` for store code: `store_log!(Warn, "Couldn't {what}: {e}")`.
/// Written now if the calling thread holds no store connection, and after
/// it has released them all if it does. See the module docs.
///
/// Like `log::log!`, it evaluates its arguments only if the logger wants
/// the line.
macro_rules! store_log {
    ($level:ident, $($arg:tt)+) => {
        if $crate::store::deferred_log::enabled(::log::Level::$level, ::std::module_path!()) {
            $crate::store::deferred_log::log(
                ::log::Level::$level,
                ::std::module_path!(),
                ::std::format_args!($($arg)+),
            );
        }
    };
}
pub(in crate::store) use store_log;

/// Whether the logger wants a line at `level` from `target`. For
/// [`store_log!`].
pub(in crate::store) fn enabled(level: Level, target: &'static str) -> bool {
    #[cfg(test)]
    if capture::is_on() {
        return true;
    }
    log::log_enabled!(target: target, level)
}

/// Write `message` now or at the release. For [`store_log!`], which has
/// asked [`enabled`].
pub(in crate::store) fn log(level: Level, target: &'static str, message: fmt::Arguments<'_>) {
    if HELD.with(Cell::get) == 0 {
        write(level, target, message);
        return;
    }
    let mut line = Some(Line {
        level,
        target,
        message: message.to_string(),
        made: Instant::now(),
    });
    // The queue is gone only while the thread is being torn down, when
    // there is no later release to wait for.
    let _ = PENDING.try_with(|pending| pending.borrow_mut().extend(line.take()));
    if let Some(line) = line {
        write(line.level, line.target, format_args!("{}", line.message));
    }
}

/// One store connection held by the calling thread, counted from
/// [`Hold::take`] until this is dropped.
///
/// Drop it after the connection is released, not before: if it is the
/// thread's last, the lines kept while the thread held any are written by
/// the drop. Whatever owns the connection's guard keeps this in a field
/// after it, so the two are dropped in that order by a panic as well.
///
/// There is no other way to change the count, and a `Hold` cannot leave
/// its thread, so every count taken is given back on the thread that took
/// it.
pub(in crate::store) struct Hold {
    /// Not `Send`: the count is the thread's own.
    _on_this_thread: PhantomData<*const ()>,
}

impl Hold {
    /// The calling thread has taken a store connection.
    pub(in crate::store) fn take() -> Self {
        HELD.with(|held| held.set(held.get() + 1));
        Self {
            _on_this_thread: PhantomData,
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let still_held = HELD.with(|held| {
            let left = held.get().saturating_sub(1);
            held.set(left);
            left
        });
        if still_held > 0 {
            return;
        }
        // Taken out before any is written, so a write that itself takes
        // and releases a connection finds nothing to write a second time.
        let lines = PENDING
            .try_with(|pending| std::mem::take(&mut *pending.borrow_mut()))
            .unwrap_or_default();
        for line in lines {
            // Read for each line: the write before it may have waited.
            let text = line.text(Instant::now());
            write(line.level, line.target, format_args!("{text}"));
        }
    }
}

/// The one place a line reaches the logger.
fn write(level: Level, target: &'static str, message: fmt::Arguments<'_>) {
    #[cfg(test)]
    if capture::take(level, &message.to_string()) {
        return;
    }
    log::log!(target: target, level, "{message}");
}

/// Tests see the lines the calling thread writes, at the moment each would
/// have reached the logger.
#[cfg(test)]
pub(in crate::store) mod capture {
    use super::*;

    type Sink = Box<dyn FnMut(Level, &str)>;

    thread_local! {
        static SINK: RefCell<Option<Sink>> = const { RefCell::new(None) };
        /// Whether a capture is on, which stays true while its sink is
        /// out being called.
        static ON: Cell<bool> = const { Cell::new(false) };
    }

    /// Ends the capture when dropped.
    pub(in crate::store) struct Capturing;

    /// Call `sink` with each line this thread writes, in place of the
    /// logger, until the returned value is dropped.
    pub(in crate::store) fn lines(sink: impl FnMut(Level, &str) + 'static) -> Capturing {
        SINK.with(|slot| *slot.borrow_mut() = Some(Box::new(sink)));
        ON.with(|on| on.set(true));
        Capturing
    }

    impl Drop for Capturing {
        fn drop(&mut self) {
            ON.with(|on| on.set(false));
            SINK.with(|slot| *slot.borrow_mut() = None);
        }
    }

    pub(super) fn is_on() -> bool {
        ON.with(Cell::get)
    }

    /// Give the line to the sink, if there is one. The sink is out of its
    /// slot while it runs, so it may itself use the store.
    pub(super) fn take(level: Level, message: &str) -> bool {
        let Some(mut sink) = SINK.with(|slot| slot.borrow_mut().take()) else {
            return false;
        };
        sink(level, message);
        if is_on() {
            SINK.with(|slot| *slot.borrow_mut() = Some(sink));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    type Written = Rc<RefCell<Vec<(Level, String)>>>;

    /// Every line the calling thread writes while the second value lives.
    fn captured() -> (Written, capture::Capturing) {
        let written = Written::default();
        let sink = Rc::clone(&written);
        let capturing = capture::lines(move |level, message| {
            sink.borrow_mut().push((level, message.to_string()));
        });
        (written, capturing)
    }

    #[test]
    fn a_line_is_written_at_once_when_no_connection_is_held() {
        let (written, _capturing) = captured();
        store_log!(Warn, "nothing held: {}", 1);
        assert_eq!(
            *written.borrow(),
            vec![(Level::Warn, "nothing held: 1".to_string())]
        );
    }

    /// Written promptly, a kept line reads exactly as it was made.
    #[test]
    fn lines_made_under_a_connection_wait_for_its_release_in_order() {
        let (written, _capturing) = captured();
        let hold = Hold::take();
        store_log!(Warn, "first");
        store_log!(Error, "second");
        assert!(written.borrow().is_empty(), "{:?}", written.borrow());

        drop(hold);
        assert_eq!(
            *written.borrow(),
            vec![
                (Level::Warn, "first".to_string()),
                (Level::Error, "second".to_string())
            ]
        );

        // Nothing is left to write again at the next release.
        drop(Hold::take());
        assert_eq!(written.borrow().len(), 2);
    }

    /// A reader taken inside a write: releasing the reader still leaves
    /// the write connection held.
    #[test]
    fn lines_wait_for_the_last_of_two_connections() {
        let (written, _capturing) = captured();
        let outer = Hold::take();
        let inner = Hold::take();
        store_log!(Warn, "under both");
        drop(inner);
        store_log!(Warn, "under the outer one");
        assert!(written.borrow().is_empty(), "{:?}", written.borrow());

        drop(outer);
        assert_eq!(written.borrow().len(), 2);
    }

    /// The count and the queue are the thread's own: another thread's hold
    /// delays nothing here.
    #[test]
    fn another_threads_connection_does_not_delay_this_threads_lines() {
        let (written, _capturing) = captured();
        let (taken, is_taken) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _hold = Hold::take();
                taken.send(()).unwrap();
                let _ = released.recv();
            });
            is_taken.recv().unwrap();
            store_log!(Info, "mine");
            assert_eq!(written.borrow().len(), 1);
            drop(release);
        });
    }

    /// A panic under a hold unwinds through it: the count comes down and
    /// the lines made under it are written, as at any other release.
    #[test]
    fn a_hold_dropped_by_a_panic_is_given_back() {
        let (written, _capturing) = captured();
        let panicked = std::panic::catch_unwind(|| {
            let _hold = Hold::take();
            store_log!(Warn, "before the panic");
            panic!("under the hold");
        });
        assert!(panicked.is_err());
        assert_eq!(
            *written.borrow(),
            vec![(Level::Warn, "before the panic".to_string())]
        );

        store_log!(Warn, "nothing held");
        assert_eq!(written.borrow().len(), 2);
    }

    fn line_made_at(made: Instant) -> Line {
        Line {
            level: Level::Warn,
            target: module_path!(),
            message: "Slow store checkpoint: 1.800s".to_string(),
            made,
        }
    }

    /// The logger stamps a kept line with the time of the release. Past
    /// the threshold the line says how long before that it was made; under
    /// it the line is the message and nothing else.
    #[test]
    fn a_line_written_late_says_how_long_after_it_was_made() {
        let made = Instant::now();
        let line = line_made_at(made);
        assert_eq!(line.text(made), "Slow store checkpoint: 1.800s");
        assert_eq!(
            line.text(made + WORTH_SAYING_LATE - Duration::from_millis(1)),
            "Slow store checkpoint: 1.800s"
        );
        assert_eq!(
            line.text(made + WORTH_SAYING_LATE),
            "Slow store checkpoint: 1.800s (logged 1.0s after it happened, once the store \
             connection was released)"
        );
        assert_eq!(
            line.text(made + Duration::from_millis(1_194_260)),
            "Slow store checkpoint: 1.800s (logged 1194.3s after it happened, once the store \
             connection was released)"
        );
    }

    /// The same at a real release: of two lines kept under one hold, the
    /// one made long before the release says so and the one made just
    /// before it does not.
    #[test]
    fn a_release_marks_only_the_lines_it_writes_late() {
        let (written, _capturing) = captured();
        let hold = Hold::take();
        let long_ago = Instant::now()
            .checked_sub(Duration::from_secs(90))
            .expect("the clock goes back 90 s");
        PENDING.with(|pending| pending.borrow_mut().push(line_made_at(long_ago)));
        store_log!(Warn, "just now");
        drop(hold);

        let written = written.borrow();
        let [(_, late), (_, prompt)] = written.as_slice() else {
            panic!("two lines: {written:?}");
        };
        let after = late
            .strip_prefix("Slow store checkpoint: 1.800s (logged 9")
            .unwrap_or_else(|| panic!("not marked late: {late}"));
        assert!(
            after.ends_with("s after it happened, once the store connection was released)"),
            "{late}"
        );
        assert_eq!(prompt, "just now");
    }
}
