//! Keeps macOS from throttling Staged while it is working, serving, or
//! waiting to act.
//!
//! When macOS puts the process into App Nap or background throttling, its
//! threads drop to priority 4 and its timers are coalesced. On a loaded
//! machine that is close to a stop. A session's agent answer sits unread in
//! the pipe and its setup timer fires late: the ACP startup timeouts were
//! traced to exactly that kind of stall. With no session running it is worse:
//! the backend has gone silent for 23 and then 49 minutes with the machine
//! awake, a 90 s timeout firing 49 minutes late, while a browser client
//! waited on it.
//!
//! An `NSProcessInfo` activity tells the system the process is doing work the
//! user asked for, which opts it out of both. One activity is shared by
//! everything that needs the process responsive ([`HoldReason`]): it begins
//! with the first holder and ends when the last lets go.
//!
//! - **A running session.** Every session's agent I/O, setup timer and MCP
//!   servers run on that session's own thread in this process. Each
//!   [`SessionRegistry`] entry holds an [`ActivityHold`]. Tying it to the
//!   registry entry covers every kind of run (a direct start, a pipeline, a
//!   reattach, a Pikchr child session), and dropping the entry on any path,
//!   a panic's unwinding included, releases it.
//! - **The web server.** With the server enabled the process answers a
//!   browser whenever one asks, and nothing on this side knows when the next
//!   request is due. Held from setup for the life of the process
//!   ([`hold_for_web_server`]).
//! - **A connected web client.** Each `/api/events` socket holds an
//!   [`ActivityHold`] for as long as it is open, whatever is serving it.
//! - **An armed wake-up.** A wake-up is a promise to start a session later,
//!   when the sessions it waits on end or its check-in falls due, and the
//!   service that keeps the promise runs on a timer
//!   (`session_wakeups::spawn`). Held from the moment a wake-up is armed
//!   until a pass of that service finds none left ([`wakeup_armed`],
//!   [`settle_armed_wakeups`]).
//!
//! The first and third are entered and left, so they are counted: a guard
//! each. The other two are conditions that are read, so each is an
//! [`ActivityLatch`]: one hold that is on or off.
//!
//! The activity allows idle system sleep and display sleep: those are not
//! what stalls a thread here, and Staged should not keep a laptop awake.
//! (Nor does keeping the machine awake help: `caffeinate -i` stops idle
//! sleep and leaves App Nap alone.) Other platforms have no equivalent and
//! take no action.
//!
//! [`SessionRegistry`]: crate::session_runner::SessionRegistry

mod latch;
#[cfg(test)]
mod tests;

use std::sync::{Mutex, MutexGuard};

pub(crate) use latch::{ActivityLatch, Observed};

/// Why the process activity is held: what Staged is doing, or waiting to
/// do, that throttling would stall. See the module docs for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldReason {
    Session,
    WebServer,
    WebClient,
    ArmedWakeup,
}

impl HoldReason {
    /// The holder, as the log names it.
    fn describe(self) -> &'static str {
        match self {
            Self::Session => "a running session",
            Self::WebServer => "the web server being enabled",
            Self::WebClient => "a connected web client",
            Self::ArmedWakeup => "an armed wake-up",
        }
    }
}

/// What the refcount begins and ends. A trait so the counting can be tested
/// without the real `NSProcessInfo`.
pub(crate) trait ActivityBackend: Sync {
    /// The handle a begun activity is ended with.
    type Token: Send;

    /// Begin the activity, or `None` when the platform has none (or it could
    /// not be begun). A `None` is retried on the next first holder.
    fn begin(&self) -> Option<Self::Token>;

    /// End an activity [`begin`](Self::begin) returned.
    fn end(&self, token: Self::Token);
}

struct State<T> {
    holders: usize,
    token: Option<T>,
}

/// A process activity held while at least one [`ActivityGuard`] is alive.
pub(crate) struct ActivityRefcount<B: ActivityBackend> {
    backend: B,
    state: Mutex<State<B::Token>>,
}

impl<B: ActivityBackend> ActivityRefcount<B> {
    pub(crate) const fn new(backend: B) -> Self {
        Self {
            backend,
            state: Mutex::new(State {
                holders: 0,
                token: None,
            }),
        }
    }

    /// Take a holder for `reason`, beginning the activity if this is the
    /// first.
    pub(crate) fn acquire(&self, reason: HoldReason) -> ActivityGuard<'_, B> {
        let mut state = self.lock();
        state.holders += 1;
        if state.holders == 1 {
            state.token = self.backend.begin();
            if state.token.is_some() {
                log::info!(
                    "Began the macOS process activity for {}: App Nap and background \
                     throttling are off until nothing holds it",
                    reason.describe()
                );
            }
        }
        ActivityGuard {
            refcount: self,
            reason,
        }
    }

    fn release(&self, reason: HoldReason) {
        let mut state = self.lock();
        state.holders = state.holders.saturating_sub(1);
        if state.holders == 0 {
            if let Some(token) = state.token.take() {
                self.backend.end(token);
                log::info!(
                    "Ended the macOS process activity: {} was the last thing holding it, \
                     so App Nap and background throttling apply again",
                    reason.describe()
                );
            }
        }
    }

    /// Never panics: a release runs in `Drop`, possibly while unwinding, and
    /// the count is still right after a poisoning panic (it happened in a
    /// backend call, after the count was updated).
    fn lock(&self) -> MutexGuard<'_, State<B::Token>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn holders(&self) -> usize {
        self.lock().holders
    }
}

/// One holder of an [`ActivityRefcount`]; dropping it releases the hold.
#[must_use = "the activity is held only while the guard is alive"]
pub(crate) struct ActivityGuard<'a, B: ActivityBackend> {
    refcount: &'a ActivityRefcount<B>,
    reason: HoldReason,
}

impl<B: ActivityBackend> Drop for ActivityGuard<'_, B> {
    fn drop(&mut self) {
        self.refcount.release(self.reason);
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::{NSObjectProtocol, ProtocolObject};
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

    /// User-initiated work, which opts out of App Nap and timer/IO
    /// throttling, without the idle-system-sleep assertion the plain
    /// `UserInitiated` adds. Not `LatencyCritical`: Apple reserves that for
    /// media-style timing precision, and the stall it addresses is the
    /// throttled priority band, which `UserInitiated` already leaves.
    const OPTIONS: NSActivityOptions = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep;
    const REASON: &str = "Staged is running agent sessions or serving its clients";

    pub(crate) struct ProcessInfoActivity;

    pub(crate) struct ActivityToken(Retained<ProtocolObject<dyn NSObjectProtocol>>);

    // SAFETY: the token is an opaque object `NSProcessInfo` hands back only so
    // it can be passed to `endActivity:`; nothing here calls into it, and
    // `NSProcessInfo`'s activity methods may be called from any thread.
    unsafe impl Send for ActivityToken {}

    impl super::ActivityBackend for ProcessInfoActivity {
        type Token = ActivityToken;

        fn begin(&self) -> Option<ActivityToken> {
            // The threads that get here (a session's, a runtime worker) have
            // no autorelease pool of their own.
            autoreleasepool(|_| {
                let reason = NSString::from_str(REASON);
                let activity =
                    NSProcessInfo::processInfo().beginActivityWithOptions_reason(OPTIONS, &reason);
                Some(ActivityToken(activity))
            })
        }

        fn end(&self, token: ActivityToken) {
            autoreleasepool(|_| {
                // SAFETY: `token` is the object `beginActivityWithOptions:reason:`
                // returned, ended once (the refcount takes it out of its state).
                unsafe { NSProcessInfo::processInfo().endActivity(&token.0) };
            });
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub(crate) struct ProcessInfoActivity;

    impl super::ActivityBackend for ProcessInfoActivity {
        type Token = ();

        fn begin(&self) -> Option<()> {
            None
        }

        fn end(&self, _token: ()) {}
    }
}

type Platform = platform::ProcessInfoActivity;

static ACTIVITY: ActivityRefcount<Platform> = ActivityRefcount::new(platform::ProcessInfoActivity);
static WEB_SERVER: ActivityLatch<'static, Platform> =
    ActivityLatch::new(&ACTIVITY, HoldReason::WebServer);
static ARMED_WAKEUPS: ActivityLatch<'static, Platform> =
    ActivityLatch::new(&ACTIVITY, HoldReason::ArmedWakeup);

/// One counted hold on the process activity; dropping it lets go.
pub(crate) type ActivityHold = ActivityGuard<'static, Platform>;

/// Hold the process activity for one running session. Cheap after the first
/// holder: a mutex and a counter.
pub(crate) fn hold_for_session() -> ActivityHold {
    ACTIVITY.acquire(HoldReason::Session)
}

/// Hold the process activity for one connected web client, for as long as
/// its event socket is open.
///
/// While the web server's own hold stands ([`hold_for_web_server`]) this
/// one changes nothing. It is kept for the day that one is given up.
pub(crate) fn hold_for_web_client() -> ActivityHold {
    ACTIVITY.acquire(HoldReason::WebClient)
}

/// Hold the process activity for the rest of the process's life: the web
/// server is enabled. Calling it again does nothing.
///
/// Nothing lowers this latch, so with the web server on the activity is
/// held whether or not a client is connected, and each client's own hold
/// ([`hold_for_web_client`]) is redundant.
///
/// A change that lets this hold go while no client is connected makes the
/// clients' holds the only ones, and has to give `web_server::handle_ws` a
/// ping of its own or an idle timeout in the same change. The socket's
/// loop answers a client's pings and heartbeats, sends none itself, and
/// ends on no length of silence: a client that went away without closing
/// (a phone that left Wi-Fi) keeps its socket, and with it its hold, until
/// a send to it fails, and a process with nothing to send would hold the
/// activity for good. `the_web_server_hold_is_never_lowered` fails on such
/// a change.
pub(crate) fn hold_for_web_server() {
    WEB_SERVER.raise();
}

/// A wake-up has just been armed: hold the process activity until a pass of
/// the wake-up service finds none armed ([`settle_armed_wakeups`]).
///
/// The session that armed it is about to end its turn and let go of its own
/// hold, so this cannot wait for the service's next pass to notice the row.
pub(crate) fn wakeup_armed() {
    ARMED_WAKEUPS.raise();
}

/// Take a reading of the armed wake-ups' hold before reading the rows it
/// stands for, to give back to [`settle_armed_wakeups`].
pub(crate) fn observe_armed_wakeups() -> Observed {
    ARMED_WAKEUPS.observe()
}

/// The wake-up service read the rows after `observed` was taken and found
/// that wake-ups are (`armed`) or are not armed: hold or let go to match.
///
/// A "none armed" that is older than a [`wakeup_armed`] is ignored: the rows
/// were read before that wake-up was written, and the next pass counts it.
pub(crate) fn settle_armed_wakeups(observed: Observed, armed: bool) {
    ARMED_WAKEUPS.settle(observed, armed);
}
