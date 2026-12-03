// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // The agent reaper's watchdog is this binary re-run (see
    // `staged_lib::agent_watchdog`); it must not start the app.
    #[cfg(unix)]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(
            staged_lib::agent_watchdog::WATCHDOG_ARG,
        ))
    {
        acp_client::agent_reaper::run_watchdog();
    }
    staged_lib::run();
}
