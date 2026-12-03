//! Making sure local agents never outlive Staged.
//!
//! Local agents run in sessions of their own, off Staged's terminal (see
//! `acp_client::agent_reaper`), so nothing stops them for free when Staged
//! goes. A session ending and a quit stop them through the driver; this
//! module covers the rest:
//!
//! - [`start`] starts the watchdog — this binary re-run with
//!   [`WATCHDOG_ARG`] (see `main`) — which stops every agent still running
//!   when Staged's end of its pipe closes, however Staged died: SIGKILL, an
//!   abort, a crash, a panic, a signal.
//! - A fatal panic, and the end of every exit that goes through the event
//!   loop, stop the agents in process should the watchdog not be running
//!   ([`reap_now_if_unwatched`]).
//! - SIGINT, SIGTERM and SIGHUP quit through the ordinary shutdown (see
//!   `app_lifecycle::exit_signals`), so sessions are recorded as stopped by
//!   the quit rather than found orphaned on the next launch.

use std::thread::ThreadId;
use std::time::Duration;

pub use acp_client::agent_reaper::WATCHDOG_ARG;
use acp_client::agent_reaper::{reap_now_if_unwatched, start_watchdog};

/// How long agents get between SIGTERM and SIGKILL when Staged stops them
/// itself on its way out, with no watchdog to do it after the exit.
const IN_PROCESS_GRACE: Duration = Duration::from_millis(500);

/// Start the watchdog and the fatal-panic fallback. Call once, on the main
/// thread, before any agent can start. The outcome is for the log, which is
/// not set up yet.
pub fn start() -> Result<(), String> {
    stop_agents_on_a_fatal_panic(std::thread::current().id());
    let program = std::env::current_exe()
        .map_err(|error| format!("cannot find Staged's own binary: {error}"))?;
    start_watchdog(&program)
        .map_err(|error| format!("cannot start {} {WATCHDOG_ARG}: {error}", program.display()))
}

/// Log what [`start`] returned.
pub fn log_start(started: &Result<(), String>) {
    match started {
        Ok(()) => log::info!("Agent reaper watchdog started"),
        Err(error) => log::warn!(
            "Agent reaper watchdog not started ({error}); agents will only be stopped on exits \
             Staged sees"
        ),
    }
}

/// The end of an exit Staged sees: stop whatever agents the shutdown left,
/// unless the watchdog will.
pub fn on_exit() {
    if reap_now_if_unwatched(IN_PROCESS_GRACE) {
        log::warn!("Stopped agents left running at exit without the watchdog");
    }
}

/// A panic that ends the process — one on `main_thread`, or any when panics
/// abort — stops the agents in process when there is no watchdog. A panic on
/// another thread leaves Staged running, and its agents with it.
fn stop_agents_on_a_fatal_panic(main_thread: ThreadId) {
    let report_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report_panic(info);
        if cfg!(panic = "abort") || std::thread::current().id() == main_thread {
            reap_now_if_unwatched(IN_PROCESS_GRACE);
        }
    }));
}
