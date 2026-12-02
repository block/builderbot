//! How long the machine has been asleep, so a long gap between two ticks
//! can be told apart: a suspend, or a tick that ran late on a machine that
//! was awake the whole time.
//!
//! macOS keeps two clocks that tick at the same rate and differ only in
//! this (`clock_gettime(3)`): `CLOCK_MONOTONIC_RAW` "will continue to
//! increment while the system is asleep", and `CLOCK_UPTIME_RAW` "does not
//! increment while the system is asleep". Their difference is the time
//! asleep since boot. Reading it is two system calls and needs no
//! notification from the OS, so it fits the gate's rule of deriving
//! everything inside the tick.
//!
//! A [`Reading`] is both figures from one read of those clocks. The gate
//! takes the gap between two ticks and the time asleep across it from the
//! same two readings, so the two always describe the same stretch of time.
//! Taken apart they do not: a wall-clock time from before a sleep, paired
//! with a time asleep from after it, gives the sleep to this tick and the
//! gap to the next one, and that next tick then looks like one that ran
//! late on a machine that never slept.
//!
//! Elsewhere there is no reading, and the gate falls back to what it did
//! before: it takes every long gap for a suspend, and says it cannot tell.

/// A reading is used only if its two clocks were read within this of each
/// other. It bounds the error of a reading, and so of the difference
/// between two: well under [`super::MIN_SLEEP_MS`].
#[cfg(target_os = "macos")]
const MAX_READ_SPREAD_MS: i64 = 250;

/// The machine's clocks, read together. Only the change between two
/// readings means anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::rate_limit_scheduler) struct Reading {
    /// Milliseconds since the machine booted, time asleep included.
    pub(in crate::rate_limit_scheduler) since_boot_ms: i64,
    /// How many of those the machine was asleep for.
    pub(in crate::rate_limit_scheduler) asleep_ms: i64,
}

/// Where a tick reads the machine's clocks from: [`MachineClocks`], or a
/// machine a test moves by hand.
pub(in crate::rate_limit_scheduler) trait SleepClock:
    Send + Sync
{
    /// `None` where the platform has no such clocks, or they could not be
    /// read.
    fn read(&self) -> Option<Reading>;
}

/// The clocks of the machine the process runs on.
pub(in crate::rate_limit_scheduler) struct MachineClocks;

impl SleepClock for MachineClocks {
    fn read(&self) -> Option<Reading> {
        platform::read()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{Reading, MAX_READ_SPREAD_MS};

    fn clock_ms(clock: libc::clockid_t) -> Option<i64> {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: an out-pointer to a local `timespec`.
        let rc = unsafe { libc::clock_gettime(clock, &mut time) };
        if rc != 0 {
            return None;
        }
        Some(
            time.tv_sec
                .saturating_mul(1_000)
                .saturating_add(time.tv_nsec / 1_000_000),
        )
    }

    /// The two clocks cannot be read at one instant, and on a starved
    /// machine this thread can be switched out between the reads, which
    /// would show as time asleep that never was. So the awake clock is read
    /// on both sides of the other one: the time asleep is too large by at
    /// most the spread between those two, and a reading with a wide spread
    /// is taken again.
    ///
    /// A sleep that starts between the reads cannot split a reading. The
    /// awake clock does not move during it, so the spread stays small, and
    /// both figures come from the one read of the clock that counts sleep:
    /// either both include that sleep or neither does.
    pub(super) fn read() -> Option<Reading> {
        for _ in 0..4 {
            let awake_before = clock_ms(libc::CLOCK_UPTIME_RAW)?;
            let with_sleep = clock_ms(libc::CLOCK_MONOTONIC_RAW)?;
            let awake_after = clock_ms(libc::CLOCK_UPTIME_RAW)?;
            if awake_after.saturating_sub(awake_before) <= MAX_READ_SPREAD_MS {
                return Some(Reading {
                    since_boot_ms: with_sleep,
                    asleep_ms: with_sleep.saturating_sub(awake_before).max(0),
                });
            }
        }
        None
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::Reading;

    pub(super) fn read() -> Option<Reading> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test cannot put the machine to sleep. What it can show is the
    /// half the gate depends on to stop calling a late tick a suspend: time
    /// spent awake, here asleep on a timer as a stalled tick is, moves the
    /// time since boot and does not move the time asleep.
    #[cfg(target_os = "macos")]
    #[test]
    fn time_spent_awake_is_not_time_asleep() {
        let before = MachineClocks.read().expect("macOS has both clocks");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let after = MachineClocks.read().expect("macOS has both clocks");
        let moved = after.asleep_ms - before.asleep_ms;
        assert!(
            (-MAX_READ_SPREAD_MS..=MAX_READ_SPREAD_MS).contains(&moved),
            "the time asleep moved {moved} ms over 300 ms awake"
        );
        let elapsed = after.since_boot_ms - before.since_boot_ms;
        assert!(
            elapsed >= 299,
            "the time since boot moved {elapsed} ms over 300 ms awake"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn other_platforms_have_no_reading() {
        assert_eq!(MachineClocks.read(), None);
    }
}
