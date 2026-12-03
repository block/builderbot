//! What the store's slow reports say beyond how long something took.
//!
//! A slow lock hold has three very different causes: the query is heavy, its
//! pages were not in memory, or its thread was not being run. The duration
//! alone cannot tell them apart, so a slow report also gives:
//!
//! - **The hold itself** ([`HoldBaseline`], [`HoldStats`]): the thread's CPU
//!   time during it, the pages SQLite read into its cache, and the time
//!   its commits spent checkpointing the WAL, which they do only when the
//!   checkpoint thread has not kept the WAL down (see
//!   [`super::checkpointer`]). A hold of 26 s with 0.02 s on CPU was not
//!   computing.
//! - **The thread** ([`thread`]): its name, and whether the call ran inside
//!   an async task (where it stalls a runtime thread) or on the blocking
//!   pool.
//! - **The caller** ([`super::caller`]): the command, web route or task the
//!   work was for, where that was named.
//! - **The machine and the process** ([`slow_context`]): task role and
//!   thread priority; the load average, which wraps at 1024 on macOS and
//!   is printed with that warning; the process's page-ins, disk bytes
//!   read, CPU time and time running or runnable over the wait and hold
//!   ([`process_usage`]); and how late a thread that only sleeps woke over
//!   the same time ([`heartbeat`]), which is the direct measure of threads
//!   waiting for a CPU.
//!
//! Cost. An ordinary acquisition pays for the baselines only: one thread
//! CPU clock read (a system call of a fraction of a microsecond), one
//! SQLite counter read, one thread-local read, and a copy of the process
//! sample, which is refreshed by a system call at most once per
//! [`process_usage::BASELINE_MAX_AGE`]. The heartbeat is one thread that
//! wakes ten times a second, whatever the store is doing. Everything else
//! here runs once something is already slow.
//!
//! Also here: what each WAL checkpoint cost and how its log line reads
//! ([`checkpoint`]), and the database's size when the store opens
//! ([`database`]).

pub(super) mod checkpoint;
pub(super) mod database;
pub(super) mod heartbeat;
pub(super) mod process_usage;
pub(super) mod thread;

use std::fmt;
use std::time::{Duration, Instant};

use super::caller;
use checkpoint::CheckpointTotals;
use process_usage::UsageSample;

/// What a lock hold starts from, taken when the lock is acquired, on the
/// thread that holds it.
#[derive(Clone, Copy)]
pub(super) struct HoldBaseline {
    cpu: Option<Duration>,
    pages_read: Option<u64>,
    checkpoints: CheckpointTotals,
}

impl HoldBaseline {
    /// `pages_read` is the connection's count of pages read so far, if the
    /// lock guards one.
    pub(super) fn take(pages_read: Option<u64>) -> Self {
        Self {
            cpu: thread::cpu_time(),
            pages_read,
            checkpoints: checkpoint::totals(),
        }
    }

    /// What the hold has cost so far. `pages_read` is the count now. Call
    /// it on the holding thread: CPU time and checkpoints are per thread.
    pub(super) fn elapsed(&self, pages_read: Option<u64>) -> HoldStats {
        HoldStats {
            cpu: self
                .cpu
                .zip(thread::cpu_time())
                .map(|(before, now)| now.saturating_sub(before)),
            pages_read: self
                .pages_read
                .zip(pages_read)
                .map(|(before, now)| now.saturating_sub(before)),
            checkpoints: checkpoint::totals().since(&self.checkpoints),
        }
    }
}

/// What one lock hold cost. A part the platform or the lock cannot measure
/// is `None` and left out of the report.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct HoldStats {
    /// CPU time the holding thread used.
    pub(super) cpu: Option<Duration>,
    /// Pages SQLite read into its page cache (its cache misses). Each was a
    /// read from the file, which the OS may or may not have had in memory.
    pub(super) pages_read: Option<u64>,
    /// WAL checkpoints its commits ran themselves during the hold. The
    /// checkpoint thread's are not in any hold.
    pub(super) checkpoints: CheckpointTotals,
}

/// Follows "held 26.800s" in a report: " (0.020s on CPU, 11900 pages read,
/// 1.200s in 1 checkpoint)". Empty when nothing was measured.
impl fmt::Display for HoldStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        if let Some(cpu) = self.cpu {
            parts.push(format!("{:.3}s on CPU", cpu.as_secs_f64()));
        }
        if let Some(pages) = self.pages_read {
            parts.push(format!(
                "{pages} {} read",
                if pages == 1 { "page" } else { "pages" }
            ));
        }
        if self.checkpoints.count > 0 {
            parts.push(format!(
                "{:.3}s in {} {}",
                self.checkpoints.time.as_secs_f64(),
                self.checkpoints.count,
                if self.checkpoints.count == 1 {
                    "checkpoint"
                } else {
                    "checkpoints"
                }
            ));
        }
        if parts.is_empty() {
            Ok(())
        } else {
            write!(f, " ({})", parts.join(", "))
        }
    }
}

/// The end of a slow report: the calling thread and who its work is for
/// (see [`caller`]), how the OS is scheduling it, the machine's load, what
/// the process did since `since` (the sample taken when the slow thing
/// began), and how late the scheduling heartbeat woke since `began` (when
/// it began). Only for something already slow: this makes several system
/// calls.
///
/// Call it on the thread the slow thing ran on: the thread, its caller and
/// its scheduling are the calling thread's.
pub(super) fn slow_context(began: Instant, since: Option<&UsageSample>) -> String {
    let mut context = format!("on thread {}", thread::describe_current());
    if let Some(caller) = caller::current() {
        context.push_str(&format!(", for {caller}"));
    }
    context.push_str(&format!("; {}", acp_client::current_sched_state()));
    if let Some(usage) = since.and_then(process_usage::since) {
        context.push_str(&format!("; {usage}"));
    }
    if let Some(lateness) = heartbeat::since(began) {
        context.push_str(&format!("; {lateness}"));
    }
    context
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_stats_read_as_a_parenthesis_after_the_hold_time() {
        let stats = HoldStats {
            cpu: Some(Duration::from_millis(20)),
            pages_read: Some(11_900),
            checkpoints: CheckpointTotals {
                count: 1,
                time: Duration::from_millis(1200),
            },
        };
        assert_eq!(
            stats.to_string(),
            " (0.020s on CPU, 11900 pages read, 1.200s in 1 checkpoint)"
        );
    }

    #[test]
    fn hold_stats_leave_out_what_was_not_measured() {
        assert_eq!(HoldStats::default().to_string(), "");
        let stats = HoldStats {
            cpu: None,
            pages_read: Some(1),
            checkpoints: CheckpointTotals {
                count: 2,
                time: Duration::from_millis(30),
            },
        };
        assert_eq!(stats.to_string(), " (1 page read, 0.030s in 2 checkpoints)");
    }

    /// A hold that spins uses CPU time, and one that sleeps uses next to
    /// none: the figure that tells a heavy query from a stalled thread.
    #[cfg(unix)]
    #[test]
    fn a_hold_measures_its_own_threads_cpu_time() {
        let baseline = HoldBaseline::take(Some(10));
        let spin_until = std::time::Instant::now() + Duration::from_millis(60);
        let mut n: u64 = 0;
        while std::time::Instant::now() < spin_until {
            n = std::hint::black_box(n.wrapping_add(1));
        }
        let spun = baseline.elapsed(Some(25));
        assert_eq!(spun.pages_read, Some(15));
        assert_eq!(spun.checkpoints, CheckpointTotals::default());
        let spun_cpu = spun.cpu.expect("thread CPU time is available on unix");
        assert!(spun_cpu >= Duration::from_millis(5), "{spun_cpu:?}");

        let baseline = HoldBaseline::take(None);
        std::thread::sleep(Duration::from_millis(60));
        let slept = baseline.elapsed(None);
        assert_eq!(slept.pages_read, None);
        let slept_cpu = slept.cpu.expect("thread CPU time is available on unix");
        assert!(slept_cpu < Duration::from_millis(40), "{slept_cpu:?}");
    }

    #[test]
    fn the_slow_context_names_the_thread() {
        let context = std::thread::Builder::new()
            .name("store-diagnostics-test".to_string())
            .spawn(|| slow_context(Instant::now(), None))
            .unwrap()
            .join()
            .unwrap();
        assert!(
            context.starts_with("on thread store-diagnostics-test (ThreadId("),
            "{context}"
        );
        // No caller was named on that thread, so none is printed.
        assert!(context.contains("not a runtime thread); "), "{context}");
        assert!(!context.contains(", for "), "{context}");
    }

    /// The caller goes with the thread, ahead of the scheduling state.
    #[test]
    fn the_slow_context_names_the_caller_the_thread_is_working_for() {
        let context = caller::named(caller::Caller::web_route("get_session_messages"), || {
            slow_context(Instant::now(), None)
        });
        assert!(
            context.contains("), for web route /api/invoke/get_session_messages; "),
            "{context}"
        );
    }

    /// The heartbeat's lateness since the slow thing began ends the
    /// context, once the heartbeat is running.
    #[test]
    fn the_slow_context_ends_with_how_late_the_heartbeat_woke() {
        heartbeat::start();
        let began = Instant::now();
        std::thread::sleep(Duration::from_millis(20));
        let context = slow_context(began, None);
        let (_, lateness) = context
            .rsplit_once("; scheduling heartbeat over the last ")
            .unwrap_or_else(|| panic!("no heartbeat: {context}"));
        assert!(lateness.contains(" 100ms apart, up to "), "{context}");
        // With its caveat, so the lateness is not read as CPU starvation
        // alone.
        assert!(
            context.ends_with(
                " (a wake is late if it waited for a CPU or the OS held its timer back)"
            ),
            "{context}"
        );
    }

    /// With the process's counters the context gives CPU time beside the
    /// time running or runnable, and not the old "runnable" on its own.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_slow_context_gives_cpu_time_beside_running_or_runnable() {
        let began = Instant::now();
        let usage = process_usage::baseline(began);
        let context = slow_context(began, usage.as_ref());
        assert!(context.contains("; process over the last "), "{context}");
        assert!(
            context.contains("s on CPU, ")
                && context.contains("s running or runnable (may include earlier waits)"),
            "{context}"
        );
        assert!(context.contains(" (each wraps at 1024)"), "{context}");
    }
}
