//! How late a thread that only sleeps wakes up: scheduling delay, measured
//! by the app itself.
//!
//! The load average was the one figure a slow report gave for how busy the
//! machine was, and on macOS it wraps at 1024 (see
//! [`acp_client::SchedState::load_average`]), so it cannot say how long a
//! thread waits for a CPU. This can. One thread sleeps [`INTERVAL`] over
//! and over and records how far past the interval each wake came. It does
//! nothing else, so its lateness is what the scheduler (or a timer the OS
//! is holding back) cost a thread that was ready to run, at the default
//! priority the store's own threads run at.
//!
//! It logs nothing. A slow report asks for the wakes inside its own window
//! ([`since`]) and prints them beside the load, so the figure appears only
//! where something was already slow.
//!
//! Cost: one thread, ten wakes a second, each two clock reads and a short
//! lock that nothing else holds across a wait. It never touches the store.
//! The clock is [`Instant`], which does not advance while the machine is
//! asleep, so a wake after a suspend is not late by the suspend.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use crate::store::deferred_log::store_log;

/// How long the heartbeat sleeps between wakes.
pub(in crate::store) const INTERVAL: Duration = Duration::from_millis(100);

/// How many wakes are kept: a little over 100 s of them when they come on
/// time, longer when they are late. A report over a longer window covers
/// what is kept, and says how long that is.
const KEPT_WAKES: usize = 1024;

/// An overdue wake shorter than this is not mentioned: a report made the
/// moment a sleep ends would otherwise call it overdue.
const OVERDUE_WORTH_SAYING: Duration = Duration::from_millis(10);

/// One wake: when it came, and how long after it was due.
#[derive(Clone, Copy)]
struct Wake {
    at: Instant,
    late: Duration,
}

/// The recent wakes, oldest first.
struct History {
    wakes: VecDeque<Wake>,
    /// The start of what `wakes` covers: when the sleep that ended in the
    /// oldest kept wake began.
    covers_from: Instant,
    /// When the sleep now in progress began.
    sleeping_since: Instant,
}

impl History {
    fn starting(at: Instant) -> Self {
        Self {
            wakes: VecDeque::with_capacity(KEPT_WAKES),
            covers_from: at,
            sleeping_since: at,
        }
    }

    /// The sleep that began at `sleeping_since` ended at `at`. The next one
    /// begins now.
    fn woke(&mut self, at: Instant) {
        let late = at
            .saturating_duration_since(self.sleeping_since)
            .saturating_sub(INTERVAL);
        if self.wakes.len() == KEPT_WAKES {
            if let Some(dropped) = self.wakes.pop_front() {
                self.covers_from = dropped.at;
            }
        }
        self.wakes.push_back(Wake { at, late });
        self.sleeping_since = at;
    }

    /// How late the wakes between `since` and `now` were. A wake that was
    /// due before `since` and came after it counts for the part of its
    /// lateness inside the window. The sleep in progress counts if it is
    /// already overdue: on a starved machine that is the longest wait.
    fn lateness(&self, since: Instant, now: Instant) -> Lateness {
        let from = since.max(self.covers_from);
        let mut lateness = Lateness {
            window: now.saturating_duration_since(from),
            wakes: 0,
            worst: Duration::ZERO,
            total: Duration::ZERO,
            overdue: now
                .saturating_duration_since(self.sleeping_since)
                .saturating_sub(INTERVAL)
                .min(now.saturating_duration_since(from)),
        };
        for wake in self.wakes.iter().rev() {
            if wake.at <= from {
                break;
            }
            let late = wake.late.min(wake.at.saturating_duration_since(from));
            lateness.wakes += 1;
            lateness.worst = lateness.worst.max(late);
            lateness.total += late;
        }
        lateness
    }
}

/// How late the heartbeat woke over a window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::store) struct Lateness {
    /// The window: back to when the slow thing began, or as far as the
    /// kept wakes go.
    window: Duration,
    /// Wakes in the window. On time there are ten a second.
    wakes: usize,
    /// The latest any one of them was.
    worst: Duration,
    /// Their lateness added up: the part of the window a thread that was
    /// ready to run spent waiting.
    total: Duration,
    /// How far past due the wake still awaited is.
    overdue: Duration,
}

/// What ends the heartbeat's part of a report. A wake is late when its
/// thread waited for a CPU, and also when the OS held the sleep's timer
/// back (App Nap, timer coalescing), which it can do to an app in the
/// background however idle the machine is. The figures cannot tell the two
/// apart, so the line says that they cover both.
const TIMER_CAVEAT: &str = "a wake is late if it waited for a CPU or the OS held its timer back";

/// "scheduling heartbeat over the last 5.8s: 41 wakes 100ms apart, up to
/// 1.840s late, 2.100s late in total", then ", the next 0.412s overdue"
/// when the sleep in progress has already run over, then the caveat in
/// brackets ([`TIMER_CAVEAT`]).
impl fmt::Display for Lateness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "scheduling heartbeat over the last {:.1}s: {} {} {}ms apart, up to {:.3}s late, \
             {:.3}s late in total",
            self.window.as_secs_f64(),
            self.wakes,
            if self.wakes == 1 { "wake" } else { "wakes" },
            INTERVAL.as_millis(),
            self.worst.as_secs_f64(),
            self.total.as_secs_f64(),
        )?;
        if self.overdue >= OVERDUE_WORTH_SAYING {
            write!(f, ", the next {:.3}s overdue", self.overdue.as_secs_f64())?;
        }
        write!(f, " ({TIMER_CAVEAT})")
    }
}

/// The heartbeat's history; `None` until it starts.
static HISTORY: Mutex<Option<History>> = Mutex::new(None);

/// Start the heartbeat thread, once per process however many stores open.
/// Call it with no store connection held.
pub(in crate::store) fn start() {
    static START: Once = Once::new();
    START.call_once(|| {
        // Before the thread exists, so a report made at once finds a
        // history, if an empty one.
        *HISTORY.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(History::starting(Instant::now()));
        let spawned = std::thread::Builder::new()
            .name("sched-heartbeat".to_string())
            .spawn(beat);
        if let Err(e) = spawned {
            *HISTORY.lock().unwrap_or_else(PoisonError::into_inner) = None;
            store_log!(
                Warn,
                "Couldn't start the scheduling heartbeat thread, so slow store reports will \
                 not say how late it woke: {e}"
            );
        }
    });
}

fn beat() {
    loop {
        std::thread::sleep(INTERVAL);
        let at = Instant::now();
        if let Some(history) = HISTORY
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            history.woke(at);
        }
    }
}

/// How late the heartbeat has woken since `since`, for a report on
/// something slow that began then. `None` if the heartbeat is not running.
pub(in crate::store) fn since(since: Instant) -> Option<Lateness> {
    let now = Instant::now();
    HISTORY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|history| history.lateness(since, now))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// A history that starts at `start` and wakes at each of `wakes_at_ms`
    /// after it.
    fn history(start: Instant, wakes_at_ms: &[u64]) -> History {
        let mut history = History::starting(start);
        for at in wakes_at_ms {
            history.woke(start + ms(*at));
        }
        history
    }

    #[test]
    fn wakes_on_time_are_not_late() {
        let start = Instant::now();
        let history = history(start, &[100, 200, 300, 400, 500]);
        let lateness = history.lateness(start, start + ms(550));
        assert_eq!(
            lateness,
            Lateness {
                window: ms(550),
                wakes: 5,
                worst: Duration::ZERO,
                total: Duration::ZERO,
                overdue: Duration::ZERO,
            }
        );
        assert_eq!(
            lateness.to_string(),
            "scheduling heartbeat over the last 0.6s: 5 wakes 100ms apart, up to 0.000s late, \
             0.000s late in total (a wake is late if it waited for a CPU or the OS held its \
             timer back)"
        );
    }

    /// A starved machine: sleeps of 100 ms that end 1.84 s, 0.26 s and
    /// nothing late, then one still not back 512 ms after it began.
    #[test]
    fn late_wakes_are_reported_with_the_worst_the_total_and_the_one_overdue() {
        let start = Instant::now();
        let history = history(start, &[1_940, 2_300, 2_400]);
        let lateness = history.lateness(start, start + ms(2_912));
        assert_eq!(
            lateness,
            Lateness {
                window: ms(2_912),
                wakes: 3,
                worst: ms(1_840),
                total: ms(2_100),
                overdue: ms(412),
            }
        );
        assert_eq!(
            lateness.to_string(),
            "scheduling heartbeat over the last 2.9s: 3 wakes 100ms apart, up to 1.840s late, \
             2.100s late in total, the next 0.412s overdue (a wake is late if it waited for a \
             CPU or the OS held its timer back)"
        );
    }

    #[test]
    fn one_wake_is_singular() {
        let start = Instant::now();
        let lateness = history(start, &[130]).lateness(start, start + ms(150));
        assert!(
            lateness
                .to_string()
                .contains(": 1 wake 100ms apart, up to 0.030s late, 0.030s late in total ("),
            "{lateness}"
        );
    }

    /// Only what happened inside the window counts: wakes before it are
    /// left out, and a wake that was already late when the window opened
    /// counts for the part of its wait inside the window.
    #[test]
    fn a_report_covers_its_own_window() {
        let start = Instant::now();
        // On time at 100; then due at 200 and 900 ms late, at 1_100; then on
        // time again.
        let history = history(start, &[100, 1_100, 1_200]);

        let after_both = history.lateness(start + ms(1_150), start + ms(1_250));
        assert_eq!(
            (after_both.window, after_both.wakes, after_both.worst),
            (ms(100), 1, Duration::ZERO)
        );

        // Opens 300 ms before the late wake came: 300 ms of its wait.
        let across = history.lateness(start + ms(800), start + ms(1_250));
        assert_eq!(
            (across.wakes, across.worst, across.total),
            (2, ms(300), ms(300))
        );
    }

    /// With no wake in the window at all, the sleep in progress is what
    /// there is to report: overdue since before the window opened, so for
    /// all of it.
    #[test]
    fn a_sleep_in_progress_counts_once_it_is_overdue() {
        let start = Instant::now();
        let history = history(start, &[100]);
        let waiting = history.lateness(start + ms(400), start + ms(2_100));
        assert_eq!(
            waiting,
            Lateness {
                window: ms(1_700),
                wakes: 0,
                worst: Duration::ZERO,
                total: Duration::ZERO,
                overdue: ms(1_700),
            }
        );
        assert_eq!(
            waiting.to_string(),
            "scheduling heartbeat over the last 1.7s: 0 wakes 100ms apart, up to 0.000s late, \
             0.000s late in total, the next 1.700s overdue (a wake is late if it waited for a \
             CPU or the OS held its timer back)"
        );
        // Not overdue yet, or by too little to say.
        let on_time = history.lateness(start + ms(100), start + ms(205));
        assert_eq!(on_time.overdue, ms(5));
        assert!(!on_time.to_string().contains("overdue"), "{on_time}");
    }

    /// A window that reaches back past what is kept covers what is kept,
    /// and says how long that is.
    #[test]
    fn a_window_longer_than_the_history_is_cut_to_it() {
        let start = Instant::now();
        let mut history = History::starting(start);
        let total = KEPT_WAKES as u64 + 10;
        for wake in 1..=total {
            history.woke(start + ms(wake * 100));
        }
        let now = start + ms(total * 100);
        let lateness = history.lateness(start, now);
        assert_eq!(lateness.wakes, KEPT_WAKES);
        assert_eq!(lateness.window, ms(KEPT_WAKES as u64 * 100));

        // And one that began before the heartbeat did starts with it.
        let fresh = History::starting(start);
        assert_eq!(
            fresh.lateness(start - ms(5_000), start + ms(50)).window,
            ms(50)
        );
    }

    /// The thread itself: started once, it wakes about ten times a second
    /// and a report finds those wakes.
    #[test]
    fn the_heartbeat_thread_records_its_wakes() {
        start();
        start();
        let began = Instant::now();
        let deadline = began + Duration::from_secs(30);
        let lateness = loop {
            std::thread::sleep(INTERVAL);
            let lateness = since(began).expect("the heartbeat is running");
            if lateness.wakes >= 3 {
                break lateness;
            }
            assert!(Instant::now() < deadline, "no wakes recorded: {lateness}");
        };
        assert!(lateness.window <= began.elapsed());
        assert!(lateness.worst <= lateness.total);
        assert!(lateness.total <= lateness.window, "{lateness}");
    }
}
