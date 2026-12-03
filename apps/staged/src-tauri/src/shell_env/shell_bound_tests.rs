//! [`ShellEnvCache::get_within_shell_bound`]: the wait a session start makes
//! for its directory's env. The bound counts from the capture's shell
//! starting, not from the call, and running it out leaves the capture alone.
//!
//! Real captures through the fake shell of `capture_limit_tests`, which
//! sleeps for whatever the directory's `.delay` file says.

use super::capture_limit_tests::{
    canonical, dir_with_delay, entry_is_in_flight, entry_is_ready, hold_every_slot,
    in_flight_promise, launch_dirs, timing_out_cache, tracking_cache, wait_until,
};
use super::*;

/// Longer than any capture here takes, so a wait that ends on it is a
/// failure and not a pass.
const AMPLE: Duration = Duration::from_secs(60);

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime")
}

fn path_of(env: &ShellEnv) -> Option<String> {
    env.vars()
        .iter()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| value.clone())
}

/// A shell that is still running when it has had the bound: the caller
/// stops waiting then, not at the capture timeout. The capture is left in
/// flight, lands, and the next caller has it from the cache with no second
/// shell. The capture's summary counts the caller as one that gave up.
#[test]
fn a_shell_past_the_bound_ends_the_wait_and_the_capture_still_lands() {
    let log = tempfile::tempdir().expect("tempdir");
    let scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_with_delay(scratch.path(), "wt", "2");
    let (cache, _shell) = tracking_cache(log.path(), scratch.path());
    let runtime = runtime();

    let bound = Duration::from_millis(300);
    let started = Instant::now();
    let waited_out = runtime
        .block_on(cache.get_within_shell_bound(&dir, bound))
        .expect("lookup");
    let waited = started.elapsed();
    let ShellBounded::StillCapturing { shell_ran } = waited_out else {
        panic!("the shell sleeps for 2 s: {waited_out:?}");
    };
    assert!(shell_ran >= bound, "gave up early: {shell_ran:?}");
    assert!(
        waited < Duration::from_millis(1500),
        "sat through the shell: {waited:?}"
    );

    assert!(
        entry_is_in_flight(&cache, &dir),
        "the capture must be left in flight"
    );
    {
        let promise = in_flight_promise(&cache, &dir);
        let waits = promise.waits.lock().unwrap();
        assert_eq!((waits.waiters, waits.gave_up), (1, 1));
    }

    wait_until("the capture to land", || entry_is_ready(&cache, &dir));
    let landed = runtime
        .block_on(cache.get_within_shell_bound(&dir, Duration::ZERO))
        .expect("cache hit");
    let ShellBounded::Ready(env) = landed else {
        panic!("the snapshot is cached: {landed:?}");
    };
    assert_eq!(path_of(&env).as_deref(), Some("/usr/bin:/bin"));
    assert_eq!(launch_dirs(log.path()), vec![canonical(&dir)]);
}

/// Time queued for a slot is not charged to the bound. With every slot
/// held, the caller is still waiting at several times its bound and no shell
/// has started; once a slot frees, the shell runs inside the bound and the
/// caller gets the capture.
#[test]
fn time_in_the_slot_queue_is_not_counted() {
    let log = tempfile::tempdir().expect("tempdir");
    let scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_with_delay(scratch.path(), "wt", "0");
    let (cache, _shell) = tracking_cache(log.path(), scratch.path());
    let runtime = runtime();

    // Captures elsewhere hold every slot.
    let storm = hold_every_slot(&cache);

    // Generous for a shell that does not sleep, on a busy machine.
    let bound = Duration::from_secs(20);
    let caller = runtime.spawn({
        let (cache, dir) = (cache.clone(), dir.clone());
        async move { cache.get_within_shell_bound(&dir, bound).await }
    });
    wait_until("its capture to be queued", || cache.slots.queued() == 1);

    // A bound of 300 ms from the call would have run out long since.
    let queued_bound = Duration::from_millis(300);
    let queued_caller = runtime.spawn({
        let (cache, dir) = (cache.clone(), dir.clone());
        async move { cache.get_within_shell_bound(&dir, queued_bound).await }
    });
    wait_until("the second caller to join", || {
        in_flight_promise(&cache, &dir)
            .waits
            .lock()
            .unwrap()
            .waiters
            == 2
    });
    std::thread::sleep(queued_bound * 4);
    assert!(!caller.is_finished() && !queued_caller.is_finished());
    assert!(launch_dirs(log.path()).is_empty(), "no shell yet");
    assert_eq!(
        in_flight_promise(&cache, &dir)
            .waits
            .lock()
            .unwrap()
            .gave_up,
        0
    );

    drop(storm);
    let got = runtime
        .block_on(caller)
        .expect("caller task")
        .expect("lookup");
    assert!(matches!(got, ShellBounded::Ready(_)), "{got:?}");
    // The short-bound caller ends one way or the other once the shell has
    // run; what matters is that it was still waiting while queued.
    runtime
        .block_on(queued_caller)
        .expect("caller task")
        .expect("lookup");
    assert_eq!(launch_dirs(log.path()), vec![canonical(&dir)]);
}

/// A caller waiting on the capture puts it in the queue's front tier, as a
/// caller of `get` does: with every slot held and a prewarm queued first,
/// the capture a session start is waiting for is the one the freed slot
/// goes to.
#[test]
fn the_waited_on_capture_goes_ahead_of_prewarms() {
    let log = tempfile::tempdir().expect("tempdir");
    let scratch = tempfile::tempdir().expect("tempdir");
    let (cache, _shell) = tracking_cache(log.path(), scratch.path());
    let prewarmed = dir_with_delay(scratch.path(), "wt-prewarm", "0");
    let needed = dir_with_delay(scratch.path(), "wt-session", "0");
    let runtime = runtime();

    let mut held = hold_every_slot(&cache);
    cache.prewarm(&prewarmed);
    wait_until("the prewarm to queue", || cache.slots.queued() == 1);
    let caller = runtime.spawn({
        let (cache, dir) = (cache.clone(), needed.clone());
        async move { cache.get_within_shell_bound(&dir, AMPLE).await }
    });
    wait_until("the session's capture to queue", || {
        cache.slots.queued() == 2
    });

    drop(held.pop());
    let got = runtime
        .block_on(caller)
        .expect("caller task")
        .expect("lookup");
    assert!(matches!(got, ShellBounded::Ready(_)), "{got:?}");
    wait_until("the prewarm to land", || entry_is_ready(&cache, &prewarmed));
    drop(held);

    assert_eq!(
        launch_dirs(log.path()),
        vec![canonical(&needed), canonical(&prewarmed)]
    );
}

/// The bound is the capture's, not the caller's. A caller that joins a
/// capture whose shell is already past the bound does not wait at all, so a
/// startup retry or a second session in the directory does not sit the
/// bound out again.
#[test]
fn a_caller_joining_a_shell_already_past_the_bound_does_not_wait() {
    let log = tempfile::tempdir().expect("tempdir");
    let scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_with_delay(scratch.path(), "wt", "4");
    let (cache, _shell) = tracking_cache(log.path(), scratch.path());
    let runtime = runtime();

    let bound = Duration::from_millis(1500);
    let first = runtime
        .block_on(cache.get_within_shell_bound(&dir, bound))
        .expect("lookup");
    assert!(
        matches!(first, ShellBounded::StillCapturing { .. }),
        "{first:?}"
    );

    let started = Instant::now();
    let second = runtime
        .block_on(cache.get_within_shell_bound(&dir, bound))
        .expect("lookup");
    let waited = started.elapsed();
    let ShellBounded::StillCapturing { shell_ran } = second else {
        panic!("the shell sleeps for 4 s: {second:?}");
    };
    assert!(shell_ran >= bound, "{shell_ran:?}");
    assert!(
        waited < bound / 2,
        "waited on a shell already past the bound: {waited:?}"
    );
    assert_eq!(launch_dirs(log.path()), vec![canonical(&dir)]);
}

/// A capture that finishes inside the bound is returned, seen from the
/// directory asked for, and a cached one comes back without a wait.
#[test]
fn a_capture_inside_the_bound_is_returned_and_then_cached() {
    let log = tempfile::tempdir().expect("tempdir");
    let scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_with_delay(scratch.path(), "wt", "0");
    let (cache, _shell) = tracking_cache(log.path(), scratch.path());
    let runtime = runtime();

    for _ in 0..2 {
        let got = runtime
            .block_on(cache.get_within_shell_bound(&dir, AMPLE))
            .expect("lookup");
        let ShellBounded::Ready(env) = got else {
            panic!("the shell does not sleep: {got:?}");
        };
        assert_eq!(path_of(&env).as_deref(), Some("/usr/bin:/bin"));
    }
    assert_eq!(launch_dirs(log.path()), vec![canonical(&dir)]);
}

/// Dropping the wait, which is what a session stop does to it, leaves the
/// capture running: it lands, and the next caller has it from the cache.
#[test]
fn a_dropped_wait_leaves_the_capture_running() {
    let log = tempfile::tempdir().expect("tempdir");
    let scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_with_delay(scratch.path(), "wt", "1");
    let (cache, _shell) = tracking_cache(log.path(), scratch.path());
    let runtime = runtime();

    let dropped = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_millis(200),
            cache.get_within_shell_bound(&dir, AMPLE),
        )
        .await
    });
    assert!(dropped.is_err(), "the shell sleeps for 1 s");
    assert!(entry_is_in_flight(&cache, &dir));

    wait_until("the capture to land", || entry_is_ready(&cache, &dir));
    assert_eq!(launch_dirs(log.path()), vec![canonical(&dir)]);
}

/// A capture killed at the capture timeout while the caller waits fails the
/// wait as a capture timeout, and so does the lookup after it, at once,
/// behind the timed-out mark. Callers tell both from a failed shell.
#[test]
fn a_capture_timeout_inside_the_bound_is_reported_as_one() {
    let log = tempfile::tempdir().expect("tempdir");
    let scratch = tempfile::tempdir().expect("tempdir");
    let dir = dir_with_delay(scratch.path(), "wt", "30");
    let (cache, _shell) = timing_out_cache(
        log.path(),
        scratch.path(),
        CaptureTimeouts {
            // Long enough for the shell to log its launch on a busy machine.
            shell: Duration::from_secs(2),
            group: Duration::from_secs(3),
            retry_after: Duration::from_secs(600),
        },
    );
    let runtime = runtime();

    let killed = runtime
        .block_on(cache.get_within_shell_bound(&dir, AMPLE))
        .expect_err("the shell is killed at the capture timeout");
    assert!(is_capture_timeout(&killed), "{killed}");

    let started = Instant::now();
    let marked = runtime
        .block_on(cache.get_within_shell_bound(&dir, AMPLE))
        .expect_err("the root is marked timed out");
    assert!(is_recent_timeout(&marked), "{marked}");
    assert!(started.elapsed() < Duration::from_millis(400));
    assert_eq!(launch_dirs(log.path()), vec![canonical(&dir)]);
}
