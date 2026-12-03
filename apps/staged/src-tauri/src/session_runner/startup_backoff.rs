//! The wait before a timed-out startup is retried.
//!
//! A setup step that timed out is retried once on a fresh agent process (see
//! `startup_restart`). That retry used to start at once. A setup times out
//! when the machine is too busy to start an agent within a step's deadline,
//! and it is no less busy the moment after: on 2026-12-02, 12 of the 13
//! sessions whose `initialize` timed out timed out a second time, each
//! having added one more agent process to the load that stalled the first.
//!
//! So the retry waits first: [`RetryBackoff::DEFAULT`], half a minute to a
//! minute. The length is picked at random within that, so the sessions that
//! timed out together (they were started together) do not all come back in
//! the same instant.
//!
//! The wait is between connections. The failed one has settled and its agent
//! process is gone, so the run holds no setup slot (`acp_client::SetupGate`)
//! while it waits, and other sessions launch meanwhile; the retry queues for
//! a slot like any launch once the wait is over. A Stop, or a quit, ends the
//! wait at once, and the run then ends as one stopped before it launched
//! anything.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// How long a run waits before it retries a setup that timed out: between
/// `min` and `max`, evenly spread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RetryBackoff {
    pub(super) min: Duration,
    pub(super) max: Duration,
}

impl RetryBackoff {
    /// Long enough for a burst of launches to get through setup (three at a
    /// time, see `acp_client::SetupGate`) before the retry adds to it, and
    /// short next to the two setup timeouts the run sits through either way.
    pub(super) const DEFAULT: Self = Self {
        min: Duration::from_secs(30),
        max: Duration::from_secs(60),
    };

    /// The wait that `random` picks, to the millisecond.
    pub(super) fn delay(&self, random: u64) -> Duration {
        let spread = self.max.saturating_sub(self.min).as_millis() as u64;
        self.min + Duration::from_millis(random % spread.saturating_add(1))
    }

    /// Wait out one backoff for `session_id`, unless `cancel` fires first (a
    /// cancel already in before the call included).
    pub(super) async fn wait(&self, session_id: &str, cancel: &CancellationToken) -> BackoffEnd {
        let delay = self.delay(rand::random());
        log::info!(
            "Session {session_id}: waiting {:.1}s before retrying its timed-out ACP setup",
            delay.as_secs_f64()
        );
        let waiting_since = tokio::time::Instant::now();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                log::info!(
                    "Session {session_id}: stopped {:.1}s into the wait before its ACP setup \
                     retry; no agent is started",
                    waiting_since.elapsed().as_secs_f64()
                );
                BackoffEnd::Stopped
            }
            _ = tokio::time::sleep(delay) => BackoffEnd::Elapsed,
        }
    }
}

impl Default for RetryBackoff {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// How a wait before a restart ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackoffEnd {
    /// It ran out, or there was none to sit out: make the next connection.
    Elapsed,
    /// The session was stopped while it waited: make none.
    Stopped,
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "session";

    #[test]
    fn the_default_wait_is_between_half_a_minute_and_a_minute() {
        let backoff = RetryBackoff::default();
        assert_eq!(backoff.delay(0), Duration::from_secs(30));
        assert_eq!(backoff.delay(30_000), Duration::from_secs(60));
        // Wherever the random number lands, the wait stays in range.
        for random in [1, 29_999, 30_001, 123_456_789, u64::MAX - 1, u64::MAX] {
            let delay = backoff.delay(random);
            assert!(
                (backoff.min..=backoff.max).contains(&delay),
                "{random} picked {delay:?}"
            );
        }
    }

    /// Sessions that timed out together are not retried together.
    #[test]
    fn different_random_numbers_pick_different_waits() {
        let backoff = RetryBackoff::default();
        assert_eq!(backoff.delay(12_345), Duration::from_millis(42_345));
        assert_ne!(backoff.delay(12_345), backoff.delay(12_346));
    }

    #[test]
    fn a_backoff_with_no_spread_always_waits_its_minimum() {
        let fixed = RetryBackoff {
            min: Duration::from_secs(5),
            max: Duration::from_secs(5),
        };
        assert_eq!(fixed.delay(0), Duration::from_secs(5));
        assert_eq!(fixed.delay(u64::MAX), Duration::from_secs(5));
        // A range given backwards is read as its minimum, not a panic.
        let backwards = RetryBackoff {
            min: Duration::from_secs(5),
            max: Duration::from_secs(1),
        };
        assert_eq!(backwards.delay(u64::MAX), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_lasts_the_backoff() {
        let backoff = RetryBackoff::default();
        let started = tokio::time::Instant::now();

        let end = backoff.wait(SESSION, &CancellationToken::new()).await;

        assert_eq!(end, BackoffEnd::Elapsed);
        let waited = started.elapsed();
        assert!(
            (backoff.min..=backoff.max).contains(&waited),
            "waited {waited:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_ends_the_wait_at_once() {
        let backoff = RetryBackoff::default();
        let cancel = CancellationToken::new();
        let started = tokio::time::Instant::now();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(7)).await;
            stop.cancel();
        });

        let end = backoff.wait(SESSION, &cancel).await;

        assert_eq!(end, BackoffEnd::Stopped);
        assert_eq!(started.elapsed(), Duration::from_secs(7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_already_stopped_does_not_wait() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let started = tokio::time::Instant::now();

        let end = RetryBackoff::default().wait(SESSION, &cancel).await;

        assert_eq!(end, BackoffEnd::Stopped);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    /// Even with no wait left to sit out, a stopped session is not retried.
    #[tokio::test(start_paused = true)]
    async fn a_stop_wins_over_a_wait_that_is_already_over() {
        let none = RetryBackoff {
            min: Duration::ZERO,
            max: Duration::ZERO,
        };
        let cancel = CancellationToken::new();
        assert_eq!(none.wait(SESSION, &cancel).await, BackoffEnd::Elapsed);
        cancel.cancel();
        assert_eq!(none.wait(SESSION, &cancel).await, BackoffEnd::Stopped);
    }
}
