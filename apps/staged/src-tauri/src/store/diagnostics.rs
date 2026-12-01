//! What the store's slow reports say beyond how long something took.
//!
//! A slow lock hold has three very different causes: the query is heavy, its
//! pages were not in memory, or its thread was not being run. The duration
//! alone cannot tell them apart, so a slow report also gives:
//!
//! - **The hold itself** ([`HoldBaseline`], [`HoldStats`]): the thread's CPU
//!   time during it, the pages SQLite read into its cache, and the time
//!   spent in WAL checkpoints. A hold of 26 s with 0.02 s on CPU was not
//!   computing.
//! - **The thread** ([`thread`]): its name, and whether the call ran inside
//!   an async task (where it stalls a runtime thread) or on the blocking
//!   pool.
//! - **The machine and the process** ([`slow_context`]): load average, task
//!   role and thread priority, and the process's page-ins, disk bytes read
//!   and runnable time over the wait and hold ([`process_usage`]).
//!
//! Cost. An ordinary acquisition pays for the baselines only: one thread
//! CPU clock read (a system call of a fraction of a microsecond), one
//! SQLite counter read, one thread-local read, and a copy of the process
//! sample, which is refreshed by a system call at most once per
//! [`process_usage::BASELINE_MAX_AGE`]. Everything else here runs once
//! something is already slow.
//!
//! Also here: the timing of each WAL checkpoint ([`checkpoint`]) and the
//! database's size when the store opens ([`database`]).

pub(super) mod checkpoint;
pub(super) mod database;
pub(super) mod process_usage;
pub(super) mod thread;

use std::fmt;
use std::time::Duration;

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
    /// WAL checkpoints run by commits during the hold.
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

/// The end of a slow report: the calling thread, how the OS is scheduling
/// it, the machine's load, and what the process did since `since` (the
/// sample taken when the slow thing began). Only for something already
/// slow: this makes several system calls.
pub(super) fn slow_context(since: Option<&UsageSample>) -> String {
    let mut context = format!(
        "on thread {}; {}",
        thread::describe_current(),
        acp_client::current_sched_state()
    );
    if let Some(usage) = since.and_then(process_usage::since) {
        context.push_str("; ");
        context.push_str(&usage.to_string());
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
            .spawn(|| slow_context(None))
            .unwrap()
            .join()
            .unwrap();
        assert!(
            context.starts_with("on thread store-diagnostics-test (ThreadId("),
            "{context}"
        );
        assert!(context.contains("not a runtime thread); "), "{context}");
    }
}
