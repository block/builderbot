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
//! its last connection, after the release ([`connection_released`], called
//! by the lock guard's drop). Lines keep the order they were made in.
//!
//! "Held" is per thread: a lock guard cannot change threads, so the thread
//! that took a connection is the one that releases it, and a count of the
//! guards a thread has is exact. A thread holding two connections (a
//! reader taken inside a write, which is a mistake but not a fatal one)
//! writes nothing until both are released.
//!
//! What a hold can queue is bounded by what it does: a line per checkpoint
//! or per failed row. A line is lost only if its thread never releases the
//! connection.

use std::cell::{Cell, RefCell};
use std::fmt;

use log::Level;

/// A line made while a connection was held.
struct Line {
    level: Level,
    /// The module that logged it, as `log::warn!` would record it.
    target: &'static str,
    message: String,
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
    });
    // The queue is gone only while the thread is being torn down, when
    // there is no later release to wait for.
    let _ = PENDING.try_with(|pending| pending.borrow_mut().extend(line.take()));
    if let Some(line) = line {
        write(line.level, line.target, format_args!("{}", line.message));
    }
}

/// The calling thread has taken a store connection.
pub(in crate::store) fn connection_taken() {
    HELD.with(|held| held.set(held.get() + 1));
}

/// The calling thread has released a store connection: call this after the
/// release, not before. If that was the last one it held, the lines kept
/// while it held any are written here.
pub(in crate::store) fn connection_released() {
    let still_held = HELD.with(|held| {
        let left = held.get().saturating_sub(1);
        held.set(left);
        left
    });
    if still_held > 0 {
        return;
    }
    // Taken out before any is written, so a write that itself takes and
    // releases a connection finds nothing to write a second time.
    let lines = PENDING
        .try_with(|pending| std::mem::take(&mut *pending.borrow_mut()))
        .unwrap_or_default();
    for line in lines {
        write(line.level, line.target, format_args!("{}", line.message));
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

    #[test]
    fn lines_made_under_a_connection_wait_for_its_release_in_order() {
        let (written, _capturing) = captured();
        connection_taken();
        store_log!(Warn, "first");
        store_log!(Error, "second");
        assert!(written.borrow().is_empty(), "{:?}", written.borrow());

        connection_released();
        assert_eq!(
            *written.borrow(),
            vec![
                (Level::Warn, "first".to_string()),
                (Level::Error, "second".to_string())
            ]
        );

        // Nothing is left to write again at the next release.
        connection_taken();
        connection_released();
        assert_eq!(written.borrow().len(), 2);
    }

    /// A reader taken inside a write: releasing the reader still leaves
    /// the write connection held.
    #[test]
    fn lines_wait_for_the_last_of_two_connections() {
        let (written, _capturing) = captured();
        connection_taken();
        connection_taken();
        store_log!(Warn, "under both");
        connection_released();
        store_log!(Warn, "under the outer one");
        assert!(written.borrow().is_empty(), "{:?}", written.borrow());

        connection_released();
        assert_eq!(written.borrow().len(), 2);
    }

    /// The count and the queue are the thread's own: another thread's hold
    /// delays nothing here.
    #[test]
    fn another_threads_connection_does_not_delay_this_threads_lines() {
        let (written, _capturing) = captured();
        std::thread::scope(|scope| {
            scope.spawn(connection_taken).join().unwrap();
        });
        store_log!(Info, "mine");
        assert_eq!(written.borrow().len(), 1);
    }
}
