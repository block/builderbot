//! The app's logger: `tauri-plugin-log`, in every build.
//!
//! The plugin's defaults (a 40 KB file, deleted when full) held about two
//! minutes of a busy session, with every agent's stderr going in at `warn`,
//! so the log of a failure was gone before anyone could read it. Release
//! builds registered no logger at all, making every `log::` call a no-op.
//!
//! A log call writes its line to the log file on the calling thread, then
//! queues a copy for the terminal (see [`terminal`]). The plugin's own
//! `Stdout` target wrote to the terminal on the calling thread, ahead of the
//! file. A terminal that stopped reading then held every thread that logged,
//! and kept their lines out of the file, until it read again.

mod terminal;
#[cfg(test)]
mod tests;

use std::sync::OnceLock;
use std::thread::ThreadId;
use std::time::Duration;

use tauri::plugin::TauriPlugin;
use tauri::Runtime;
use tauri_plugin_log::{fern, RotationStrategy, Target, TargetKind};

use terminal::{QueueLimits, TerminalSink};

/// Size at which the active log file is rotated.
const MAX_LOG_FILE_BYTES: u128 = 5_000_000;

/// Rotated files kept beside the active one. With [`MAX_LOG_FILE_BYTES`]
/// that bounds the log at about 25 MB, many hours of a busy session.
const KEPT_LOG_FILES: usize = 4;

/// What may wait for the terminal. Past it, lines go to the file only.
const TERMINAL_QUEUE: QueueLimits = QueueLimits {
    lines: 4096,
    bytes: 4 << 20,
};

/// How long an exit or a fatal panic waits for the terminal to take what is
/// queued. A terminal that is reading takes it in milliseconds; the budget
/// is what a quit pays when it is not.
const TERMINAL_FLUSH_BUDGET: Duration = Duration::from_secs(1);

/// The app's terminal queue, once [`plugin`] has started it.
static TERMINAL: OnceLock<TerminalSink> = OnceLock::new();

/// The log plugin, registered in debug and release builds alike. Call it on
/// the main thread: a panic there is the one that ends the process, and the
/// thread is recognised by this call.
pub(crate) fn plugin<R: Runtime>() -> TauriPlugin<R> {
    let file = Target::new(TargetKind::LogDir { file_name: None });
    builder(file, app_terminal()).build()
}

/// The plugin's configuration: `file`, then the terminal queue when there is
/// one. The file comes first so that a line is in it before anything else
/// is done with it.
fn builder(file: Target, terminal: Option<TerminalSink>) -> tauri_plugin_log::Builder {
    let mut targets = vec![file];
    if let Some(terminal) = terminal {
        // The record's arguments are the line as the plugin formatted it,
        // with the timestamp of the log call.
        let queue = fern::Output::call(move |record| {
            terminal.push(format!("{}\n", record.args()));
        });
        targets.push(Target::new(TargetKind::Dispatch(
            fern::Dispatch::new().chain(queue),
        )));
    }
    tauri_plugin_log::Builder::default()
        .level(log::LevelFilter::Info)
        .max_file_size(MAX_LOG_FILE_BYTES)
        .rotation_strategy(RotationStrategy::KeepSome(KEPT_LOG_FILES))
        .targets(targets)
}

/// The queue in front of stdout, started on the first call. `None` when its
/// thread could not be started; the log then goes to the file alone.
fn app_terminal() -> Option<TerminalSink> {
    if let Some(terminal) = TERMINAL.get() {
        return Some(terminal.clone());
    }
    match TerminalSink::spawn(Box::new(std::io::stdout()), TERMINAL_QUEUE) {
        Ok(terminal) => {
            if TERMINAL.set(terminal.clone()).is_ok() {
                flush_terminal_before_a_fatal_panic(std::thread::current().id());
            }
            Some(terminal)
        }
        Err(error) => {
            eprintln!("Log lines will not be printed here, only written to the log file: {error}");
            None
        }
    }
}

/// Give the terminal [`TERMINAL_FLUSH_BUDGET`] to take the queued lines.
/// For the end of the process, which stops the writer thread wherever it is.
pub(crate) fn flush_terminal() {
    if let Some(terminal) = TERMINAL.get() {
        terminal.wait_until_written(TERMINAL_FLUSH_BUDGET);
    }
}

/// Flush ahead of the panic message when the panic is about to end the
/// process: one on `main_thread`, or any when panics abort. A panic on
/// another thread leaves the writer running, and waiting there would hold
/// whatever the panicking thread has locked.
fn flush_terminal_before_a_fatal_panic(main_thread: ThreadId) {
    let report_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if cfg!(panic = "abort") || std::thread::current().id() == main_thread {
            flush_terminal();
        }
        report_panic(info);
    }));
}
