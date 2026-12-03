//! SIGINT, SIGTERM and SIGHUP: quit the way a confirmed quit does.
//!
//! Ctrl-C in the terminal Staged was started from, the terminal closing, or a
//! plain `kill`. Local agents no longer share Staged's terminal (they run in
//! sessions of their own), so those signals no longer reach them; and left to
//! their default action they would end Staged without recording anything,
//! leaving its sessions for the next launch to find orphaned. So the first
//! one runs [`shutdown_cleanup`] — no confirmation, the signal is the answer
//! — and exits. A second signal, or a shutdown that overruns
//! [`FORCED_EXIT_AFTER`], exits at once; the agent reaper's watchdog stops
//! whatever agents are left once the process is gone.

use std::time::Duration;

use tauri::AppHandle;
use tokio::signal::unix::{signal, Signal, SignalKind};

use super::shutdown_cleanup;

/// How long a signalled quit may take before the process exits anyway. Well
/// past the shutdown's own budgets, which are what a healthy quit spends.
const FORCED_EXIT_AFTER: Duration = Duration::from_secs(15);

/// Start listening for the signals. Call from inside the async runtime's
/// reach (`setup`), once.
pub(crate) fn install(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let listeners = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        );
        let (Ok(mut interrupt), Ok(mut terminate), Ok(mut hangup)) = listeners else {
            log::warn!("Cannot listen for SIGINT/SIGTERM/SIGHUP; they will end Staged at once");
            return;
        };

        let (name, number) = next_signal(&mut interrupt, &mut terminate, &mut hangup).await;
        log::info!("Received {name}; quitting and stopping sessions");
        let quitting = app.clone();
        std::thread::spawn(move || {
            shutdown_cleanup(&quitting);
            quitting.exit(128 + number);
        });

        let why = tokio::select! {
            (name, _) = next_signal(&mut interrupt, &mut terminate, &mut hangup) => {
                format!("received {name} again")
            }
            () = tokio::time::sleep(FORCED_EXIT_AFTER) => {
                format!("the quit took longer than {}s", FORCED_EXIT_AFTER.as_secs())
            }
        };
        log::warn!("Exiting at once: {why}");
        crate::agent_watchdog::on_exit();
        log::logger().flush();
        crate::app_log::flush_terminal();
        std::process::exit(128 + number);
    });
}

async fn next_signal(
    interrupt: &mut Signal,
    terminate: &mut Signal,
    hangup: &mut Signal,
) -> (&'static str, i32) {
    tokio::select! {
        _ = interrupt.recv() => ("SIGINT", libc::SIGINT),
        _ = terminate.recv() => ("SIGTERM", libc::SIGTERM),
        _ = hangup.recv() => ("SIGHUP", libc::SIGHUP),
    }
}
