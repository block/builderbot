//! What the whole process did while something in the store was slow:
//! page-ins, bytes read from disk, and time its threads spent runnable but
//! not running.
//!
//! These tell the causes of a stall apart. Runnable time far above the
//! wall time means threads were waiting for a CPU; page-ins mean memory
//! that had been paged out or file pages that were not resident; disk
//! bytes mean real I/O.
//!
//! They are counters, so a report needs one sample from when the slow
//! thing began. Taking one costs a system call, too much for every store
//! call, so [`baseline`] hands out a shared sample and refreshes it only
//! when it is older than [`BASELINE_MAX_AGE`]. A report then covers a
//! window that starts up to that long before its wait began, and says how
//! long the window was.
//!
//! macOS only (`proc_pid_rusage`); elsewhere there is no sample and the
//! report leaves this part out.

use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A baseline older than this is replaced before it is handed out.
pub(in crate::store) const BASELINE_MAX_AGE: Duration = Duration::from_millis(250);

/// The process's counters at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::store) struct UsageSample {
    at: Instant,
    counters: Counters,
}

/// Totals since the process started.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Counters {
    page_ins: u64,
    disk_bytes_read: u64,
    /// Time threads were ready to run and not running.
    runnable: Duration,
}

/// What the process did between two samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::store) struct UsageDelta {
    window: Duration,
    page_ins: u64,
    disk_bytes_read: u64,
    runnable: Duration,
}

impl fmt::Display for UsageDelta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "process over the last {:.1}s: {} {}, {:.1} MB read from disk, {:.1}s runnable",
            self.window.as_secs_f64(),
            self.page_ins,
            if self.page_ins == 1 {
                "page-in"
            } else {
                "page-ins"
            },
            self.disk_bytes_read as f64 / (1024.0 * 1024.0),
            self.runnable.as_secs_f64(),
        )
    }
}

impl UsageSample {
    fn until(&self, later: &UsageSample) -> UsageDelta {
        UsageDelta {
            window: later.at.saturating_duration_since(self.at),
            page_ins: later
                .counters
                .page_ins
                .saturating_sub(self.counters.page_ins),
            disk_bytes_read: later
                .counters
                .disk_bytes_read
                .saturating_sub(self.counters.disk_bytes_read),
            runnable: later
                .counters
                .runnable
                .saturating_sub(self.counters.runnable),
        }
    }
}

/// The shared baseline: the last sample handed out.
static BASELINE: Mutex<Option<UsageSample>> = Mutex::new(None);

/// A sample taken at most [`BASELINE_MAX_AGE`] before `now`, for a caller
/// that is starting something it may later report as slow. `None` where
/// the platform has no counters.
///
/// The ordinary cost is an uncontended lock and a copy.
pub(in crate::store) fn baseline(now: Instant) -> Option<UsageSample> {
    if !platform::SUPPORTED {
        return None;
    }
    let mut shared = BASELINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(sample) = *shared {
        if now.saturating_duration_since(sample.at) < BASELINE_MAX_AGE {
            return Some(sample);
        }
    }
    let sample = sample(now)?;
    *shared = Some(sample);
    Some(sample)
}

/// What the process has done since `baseline`. One system call.
pub(in crate::store) fn since(baseline: &UsageSample) -> Option<UsageDelta> {
    Some(baseline.until(&sample(Instant::now())?))
}

fn sample(at: Instant) -> Option<UsageSample> {
    platform::counters().map(|counters| UsageSample { at, counters })
}

#[cfg(target_os = "macos")]
mod platform {
    use super::Counters;
    use std::sync::OnceLock;
    use std::time::Duration;

    pub(super) const SUPPORTED: bool = true;

    /// `struct mach_timebase_info` from `<mach/mach_time.h>`.
    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    extern "C" {
        // Declared here: `libc` has deprecated its own binding.
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::kern_return_t;
    }

    /// Nanoseconds per Mach time unit, as a fraction. `rusage_info` gives
    /// times in Mach units, which are not nanoseconds on Apple silicon.
    fn timebase() -> Option<(u64, u64)> {
        static TIMEBASE: OnceLock<Option<(u64, u64)>> = OnceLock::new();
        *TIMEBASE.get_or_init(|| {
            let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
            // SAFETY: an out-pointer to a local of the type the call fills.
            let rc = unsafe { mach_timebase_info(&mut info) };
            (rc == libc::KERN_SUCCESS && info.denom != 0)
                .then_some((u64::from(info.numer), u64::from(info.denom)))
        })
    }

    pub(super) fn mach_time(units: u64) -> Option<Duration> {
        let (numer, denom) = timebase()?;
        let nanos = u128::from(units) * u128::from(numer) / u128::from(denom);
        Some(Duration::from_nanos(u64::try_from(nanos).ok()?))
    }

    pub(super) fn rusage() -> Option<libc::rusage_info_v4> {
        let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
        // SAFETY: the buffer is a `rusage_info_v4`, which is what the
        // flavor asks the kernel to fill; the pid is this process.
        let rc = unsafe {
            libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V4,
                info.as_mut_ptr().cast(),
            )
        };
        // SAFETY: filled on success, and zeroed to begin with.
        (rc == 0).then(|| unsafe { info.assume_init() })
    }

    pub(super) fn counters() -> Option<Counters> {
        let info = rusage()?;
        Some(Counters {
            page_ins: info.ri_pageins,
            disk_bytes_read: info.ri_diskio_bytesread,
            runnable: mach_time(info.ri_runnable_time)?,
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::Counters;

    pub(super) const SUPPORTED: bool = false;

    pub(super) fn counters() -> Option<Counters> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_at(
        at: Instant,
        page_ins: u64,
        disk_bytes_read: u64,
        runnable_ms: u64,
    ) -> UsageSample {
        UsageSample {
            at,
            counters: Counters {
                page_ins,
                disk_bytes_read,
                runnable: Duration::from_millis(runnable_ms),
            },
        }
    }

    #[test]
    fn a_delta_reads_as_what_the_process_did_over_the_window() {
        let start = Instant::now();
        let before = sample_at(start, 100, 10 * 1024 * 1024, 5_000);
        let after = sample_at(
            start + Duration::from_millis(26_900),
            1_304,
            10 * 1024 * 1024 + 50_541_363,
            315_400,
        );
        assert_eq!(
            before.until(&after).to_string(),
            "process over the last 26.9s: 1204 page-ins, 48.2 MB read from disk, 310.4s runnable"
        );
        let one = sample_at(start + Duration::from_secs(1), 101, 10 * 1024 * 1024, 5_000);
        assert_eq!(
            before.until(&one).to_string(),
            "process over the last 1.0s: 1 page-in, 0.0 MB read from disk, 0.0s runnable"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_baseline_is_reused_while_fresh_and_replaced_when_stale() {
        let now = Instant::now();
        let first = baseline(now).expect("macOS has process counters");
        // Other tests share the baseline, so it may be newer than `now`,
        // never older than the limit.
        assert!(now.saturating_duration_since(first.at) < BASELINE_MAX_AGE);

        let later = Instant::now() + BASELINE_MAX_AGE * 4;
        let replaced = baseline(later).expect("macOS has process counters");
        assert_eq!(replaced.at, later, "a stale baseline is sampled again");
        assert_eq!(
            baseline(later + Duration::from_millis(1)),
            Some(replaced),
            "a fresh one is handed out as it is"
        );
    }

    /// `rusage_info` times are in Mach units. If the conversion were wrong
    /// the process's CPU time here would not match `getrusage`, which
    /// reports seconds.
    #[cfg(target_os = "macos")]
    #[test]
    fn mach_times_convert_to_the_seconds_getrusage_reports() {
        let spin_until = Instant::now() + Duration::from_millis(100);
        let mut n: u64 = 0;
        while Instant::now() < spin_until {
            n = std::hint::black_box(n.wrapping_add(1));
        }
        let info = platform::rusage().expect("proc_pid_rusage answers for this process");
        let from_mach = platform::mach_time(info.ri_user_time + info.ri_system_time)
            .expect("a timebase")
            .as_secs_f64();

        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: an out-pointer to a local `rusage`.
        assert_eq!(
            unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
            0
        );
        // SAFETY: filled by the call above.
        let usage = unsafe { usage.assume_init() };
        let seconds = |time: libc::timeval| time.tv_sec as f64 + f64::from(time.tv_usec) / 1e6;
        let from_getrusage = seconds(usage.ru_utime) + seconds(usage.ru_stime);

        assert!(from_mach >= 0.05, "{from_mach}");
        // Read a moment apart while other tests run: close, not equal.
        let ratio = from_getrusage / from_mach;
        assert!(
            (0.5..2.0).contains(&ratio),
            "mach {from_mach}s, getrusage {from_getrusage}s"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn counters_only_go_up() {
        let before = sample(Instant::now()).expect("macOS has process counters");
        std::thread::sleep(Duration::from_millis(20));
        let delta = since(&before).expect("macOS has process counters");
        assert!(delta.window >= Duration::from_millis(20));
    }
}
