//! The refcount and the latch against a fake backend, the real platform
//! activity once, and the two call sites only the web server reaches.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct FakeBackend {
    begun: AtomicUsize,
    ended: AtomicUsize,
    /// Refuse this many `begin`s before succeeding.
    refusals: AtomicUsize,
}

impl FakeBackend {
    fn begun(&self) -> usize {
        self.begun.load(Ordering::SeqCst)
    }
    fn ended(&self) -> usize {
        self.ended.load(Ordering::SeqCst)
    }
}

impl ActivityBackend for FakeBackend {
    /// Which `begin` this was, so a test can see the right one ended.
    type Token = usize;

    fn begin(&self) -> Option<usize> {
        // Only ever called under the refcount's lock, so no race here.
        if self.refusals.load(Ordering::SeqCst) > 0 {
            self.refusals.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(self.begun.fetch_add(1, Ordering::SeqCst))
    }

    fn end(&self, token: usize) {
        assert_eq!(token + 1, self.begun(), "ended a stale activity");
        self.ended.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn begins_on_first_holder_and_ends_on_last() {
    let refcount = ActivityRefcount::new(FakeBackend::default());

    let first = refcount.acquire(HoldReason::Session);
    assert_eq!((refcount.backend.begun(), refcount.backend.ended()), (1, 0));

    let second = refcount.acquire(HoldReason::Session);
    let third = refcount.acquire(HoldReason::Session);
    assert_eq!(refcount.holders(), 3);
    assert_eq!(refcount.backend.begun(), 1, "later holders share it");

    drop(first);
    drop(third);
    assert_eq!(refcount.backend.ended(), 0, "a holder is still alive");

    drop(second);
    assert_eq!(refcount.holders(), 0);
    assert_eq!((refcount.backend.begun(), refcount.backend.ended()), (1, 1));
}

#[test]
fn begins_again_after_going_idle() {
    let refcount = ActivityRefcount::new(FakeBackend::default());

    drop(refcount.acquire(HoldReason::Session));
    drop(refcount.acquire(HoldReason::Session));
    assert_eq!((refcount.backend.begun(), refcount.backend.ended()), (2, 2));
}

#[test]
fn handing_over_between_holders_keeps_one_activity() {
    // The pipeline handoff: the replacement entry is registered before
    // the one it replaces is dropped.
    let refcount = ActivityRefcount::new(FakeBackend::default());

    let pipeline = refcount.acquire(HoldReason::Session);
    let agent = refcount.acquire(HoldReason::Session);
    drop(pipeline);
    assert_eq!((refcount.backend.begun(), refcount.backend.ended()), (1, 0));

    drop(agent);
    assert_eq!(refcount.backend.ended(), 1);
}

#[test]
fn a_refused_begin_counts_holders_and_retries_on_the_next_first() {
    let refcount = ActivityRefcount::new(FakeBackend {
        refusals: AtomicUsize::new(1),
        ..FakeBackend::default()
    });

    let refused = refcount.acquire(HoldReason::Session);
    let sharing = refcount.acquire(HoldReason::Session);
    assert_eq!(refcount.holders(), 2);
    assert_eq!(refcount.backend.begun(), 0, "not retried while held");
    drop(refused);
    drop(sharing);
    assert_eq!(refcount.backend.ended(), 0, "nothing to end");

    let retried = refcount.acquire(HoldReason::Session);
    assert_eq!(refcount.backend.begun(), 1);
    drop(retried);
    assert_eq!(refcount.backend.ended(), 1);
}

#[test]
fn a_panicking_holder_still_releases() {
    let refcount = ActivityRefcount::new(FakeBackend::default());

    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _held = refcount.acquire(HoldReason::Session);
        panic!("session thread panicked");
    }));
    assert!(unwound.is_err());
    assert_eq!(refcount.holders(), 0);
    assert_eq!((refcount.backend.begun(), refcount.backend.ended()), (1, 1));
}

#[test]
fn concurrent_holders_begin_and_end_once() {
    let refcount = ActivityRefcount::new(FakeBackend::default());
    let outer = refcount.acquire(HoldReason::Session);

    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..200 {
                    drop(refcount.acquire(HoldReason::Session));
                }
            });
        }
    });
    assert_eq!(refcount.holders(), 1);
    assert_eq!((refcount.backend.begun(), refcount.backend.ended()), (1, 0));

    drop(outer);
    assert_eq!(refcount.backend.ended(), 1);
}

#[test]
fn the_platform_activity_begins_and_ends() {
    // On macOS this calls the real NSProcessInfo; elsewhere it is a no-op.
    let refcount = ActivityRefcount::new(platform::ProcessInfoActivity);
    let held = refcount.acquire(HoldReason::Session);
    assert_eq!(
        refcount.lock().token.is_some(),
        cfg!(target_os = "macos"),
        "macOS begins a real activity; other platforms have none"
    );
    drop(held);
    assert!(refcount.lock().token.is_none());
}

// =============================================================================
// Latches: the web server, armed wake-ups
// =============================================================================

fn latch(refcount: &ActivityRefcount<FakeBackend>) -> ActivityLatch<'_, FakeBackend> {
    ActivityLatch::new(refcount, HoldReason::ArmedWakeup)
}

#[test]
fn a_latch_is_one_holder_however_often_it_is_raised() {
    // The web server's hold: raised at setup, never settled.
    let refcount = ActivityRefcount::new(FakeBackend::default());
    let web_server = ActivityLatch::new(&refcount, HoldReason::WebServer);
    assert!(!web_server.is_held());

    web_server.raise();
    web_server.raise();
    assert!(web_server.is_held());
    assert_eq!(refcount.holders(), 1);
    assert_eq!((refcount.backend.begun(), refcount.backend.ended()), (1, 0));
}

#[test]
fn a_latch_follows_what_each_reading_finds() {
    let refcount = ActivityRefcount::new(FakeBackend::default());
    let wakeups = latch(&refcount);

    // A pass at launch finds a wake-up an earlier run left armed.
    wakeups.settle(wakeups.observe(), true);
    assert_eq!((refcount.holders(), refcount.backend.begun()), (1, 1));

    // Still armed at the next pass: the same hold.
    wakeups.settle(wakeups.observe(), true);
    assert_eq!((refcount.holders(), refcount.backend.begun()), (1, 1));

    // Delivered or removed by the pass after.
    wakeups.settle(wakeups.observe(), false);
    assert!(!wakeups.is_held());
    assert_eq!((refcount.holders(), refcount.backend.ended()), (0, 1));

    // And nothing to let go of when there is still none.
    wakeups.settle(wakeups.observe(), false);
    assert_eq!((refcount.holders(), refcount.backend.ended()), (0, 1));
}

#[test]
fn a_raised_latch_keeps_the_activity_through_the_last_session_ending() {
    // What the hold is for: a session arms a wake-up and ends its turn, and
    // nothing else is running.
    let refcount = ActivityRefcount::new(FakeBackend::default());
    let wakeups = latch(&refcount);

    let session = refcount.acquire(HoldReason::Session);
    wakeups.raise();
    drop(session);
    assert_eq!(refcount.backend.ended(), 0, "the wake-up still holds it");

    // The pass that wakes the session: its run is registered before the
    // pass reports that no wake-up is left.
    let woken = refcount.acquire(HoldReason::Session);
    wakeups.settle(wakeups.observe(), false);
    assert_eq!((refcount.backend.begun(), refcount.backend.ended()), (1, 0));

    drop(woken);
    assert_eq!(refcount.backend.ended(), 1);
}

#[test]
fn a_reading_older_than_a_raise_does_not_let_go() {
    let refcount = ActivityRefcount::new(FakeBackend::default());
    let wakeups = latch(&refcount);

    // A pass starts and lists no wake-ups; one is armed before it reports.
    let before_the_arm = wakeups.observe();
    wakeups.raise();
    wakeups.settle(before_the_arm, false);
    assert!(wakeups.is_held(), "the pass did not see the new wake-up");
    assert_eq!(refcount.backend.ended(), 0);

    // The next pass reads after the raise, so its word counts.
    wakeups.settle(wakeups.observe(), false);
    assert!(!wakeups.is_held());
    assert_eq!(refcount.backend.ended(), 1);
}

#[test]
fn a_stale_reading_that_found_the_condition_true_still_holds() {
    // Holding on a stale "armed" errs towards staying responsive; the next
    // pass lets go if it was wrong.
    let refcount = ActivityRefcount::new(FakeBackend::default());
    let wakeups = latch(&refcount);

    let observed = wakeups.observe();
    wakeups.raise();
    wakeups.settle(wakeups.observe(), false);
    wakeups.settle(observed, true);
    assert!(wakeups.is_held());
}

#[test]
fn latches_and_counted_holders_share_one_activity() {
    let refcount = ActivityRefcount::new(FakeBackend::default());
    let web_server = ActivityLatch::new(&refcount, HoldReason::WebServer);
    let wakeups = latch(&refcount);

    web_server.raise();
    let client = refcount.acquire(HoldReason::WebClient);
    let session = refcount.acquire(HoldReason::Session);
    wakeups.raise();
    assert_eq!(refcount.holders(), 4);
    assert_eq!(refcount.backend.begun(), 1);

    // Everything but the web server comes and goes; the activity stays.
    drop(session);
    drop(client);
    wakeups.settle(wakeups.observe(), false);
    assert_eq!(refcount.holders(), 1);
    assert_eq!(refcount.backend.ended(), 0);
}

#[test]
fn concurrent_raises_and_readings_leave_the_latch_as_the_last_reading_found() {
    let refcount = ActivityRefcount::new(FakeBackend::default());
    let wakeups = latch(&refcount);

    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..200 {
                    wakeups.raise();
                }
            });
            scope.spawn(|| {
                for _ in 0..200 {
                    wakeups.settle(wakeups.observe(), false);
                }
            });
        }
    });
    // Held or not, it is one holder at most, and the count agrees with it.
    assert_eq!(refcount.holders(), usize::from(wakeups.is_held()));

    wakeups.settle(wakeups.observe(), false);
    assert_eq!(refcount.holders(), 0);
    assert_eq!(refcount.backend.begun(), refcount.backend.ended());
}

// =============================================================================
// Wiring
// =============================================================================

/// The text of `source` from `from` up to, not including, `until`.
fn between<'a>(source: &'a str, from: &str, until: &str) -> &'a str {
    let start = source
        .find(from)
        .unwrap_or_else(|| panic!("`{from}` not found"));
    let len = source[start..]
        .find(until)
        .unwrap_or_else(|| panic!("`{until}` not found after `{from}`"));
    &source[start..start + len]
}

/// The web server is stubbed in this tree, so nothing that runs in a test
/// reaches these two lines, and a rebase that restores the server rewrites
/// the code around both.
#[test]
fn the_web_server_and_each_of_its_clients_hold_the_activity() {
    let enabled = between(
        include_str!("../lib.rs"),
        "if web_server_enabled {",
        "app.handle().plugin(app_log::plugin())",
    );
    assert!(
        enabled.contains("process_activity::hold_for_web_server();"),
        "lib.rs must hold the process activity when STAGED_WEB_SERVER enables the web server"
    );

    let socket = between(
        include_str!("../web_server.rs"),
        "async fn handle_ws(",
        "\n}\n",
    );
    assert!(
        // Bound to a name, so it lives until the socket's loop ends.
        socket.contains("let _activity = crate::process_activity::hold_for_web_client();"),
        "handle_ws must hold the process activity for as long as the socket is open"
    );
}

/// The web server's hold is taken once and never let go, which is what
/// makes a socket that has gone quiet harmless: its own hold adds nothing.
/// A change that lowers the latch makes each socket's hold count, and
/// `handle_ws` ends a socket only when a send to it fails. It has to get a
/// ping of its own or an idle timeout in that same change (see
/// [`hold_for_web_server`](super::hold_for_web_server)), and this test is
/// then rewritten to pin that instead.
#[test]
fn the_web_server_hold_is_never_lowered() {
    let source = include_str!("../process_activity.rs");
    let uses: Vec<&str> = source
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("WEB_SERVER") && !line.starts_with("//"))
        .collect();
    assert_eq!(
        uses,
        vec![
            "static WEB_SERVER: ActivityLatch<'static, Platform> =",
            "WEB_SERVER.raise();",
        ],
        "the web server's latch is only ever raised; before lowering it, give \
         web_server::handle_ws a ping or an idle timeout, or a half-open socket holds the \
         process activity until a send to it fails"
    );
}
