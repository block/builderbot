//! The terminal copy of the log, written off the calling thread.
//!
//! A terminal that has stopped reading holds a `write(2)` to it for as long
//! as it stays stopped: 20 minutes in the log of 2026-12-01. A log call
//! therefore only queues its line here, and one thread does the writing.
//!
//! The queue is bounded. A line that does not fit is counted and not queued,
//! and the count is written to the terminal after the lines queued ahead of
//! it. Nothing is queued between the first line lost and that report, so the
//! report sits where the lines are missing.

use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How much the queue may hold. The writer takes the whole queue at once, so
/// up to twice this is in memory while a write is stuck.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QueueLimits {
    pub(crate) lines: usize,
    /// Total size of the queued lines. A line larger than this is still
    /// taken when the queue is empty.
    pub(crate) bytes: usize,
}

/// Queues lines for the terminal. Clones share one queue and one writer
/// thread, which ends once the last clone is dropped and the queue is
/// written.
#[derive(Clone)]
pub(crate) struct TerminalSink {
    queue: Arc<Queue>,
    limits: QueueLimits,
    /// Closes the queue when the last clone goes.
    _open: Arc<CloseOnDrop>,
}

struct Queue {
    state: Mutex<State>,
    /// The writer waits here for lines, a lost-line count, or the close.
    ready: Condvar,
    /// [`TerminalSink::wait_until_written`] waits here.
    written: Condvar,
}

#[derive(Default)]
struct State {
    lines: Vec<String>,
    bytes: usize,
    /// Lines refused since the writer last took the queue. All of them
    /// came after every line in `lines`.
    lost: u64,
    /// The writer holds lines it has not finished writing.
    writing: bool,
    closed: bool,
}

struct CloseOnDrop(Arc<Queue>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0.ready.notify_one();
    }
}

impl Queue {
    /// Never held across a write to the terminal, so taking it does not wait
    /// on the terminal.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl TerminalSink {
    /// Start the writer thread for `terminal`.
    pub(crate) fn spawn(terminal: Box<dyn Write + Send>, limits: QueueLimits) -> io::Result<Self> {
        let queue = Arc::new(Queue {
            state: Mutex::new(State::default()),
            ready: Condvar::new(),
            written: Condvar::new(),
        });
        let for_writer = Arc::clone(&queue);
        std::thread::Builder::new()
            .name("log-terminal".into())
            .spawn(move || write_queued(&for_writer, terminal))?;
        Ok(Self {
            _open: Arc::new(CloseOnDrop(Arc::clone(&queue))),
            queue,
            limits,
        })
    }

    /// Queue `line`, which ends in its own newline, or count it as lost.
    /// Returns without waiting for the terminal.
    pub(crate) fn push(&self, line: String) {
        let mut state = self.queue.lock();
        let fits = state.lost == 0
            && state.lines.len() < self.limits.lines
            && (state.lines.is_empty() || state.bytes + line.len() <= self.limits.bytes);
        if !fits {
            state.lost += 1;
            return;
        }
        state.bytes += line.len();
        state.lines.push(line);
        drop(state);
        self.queue.ready.notify_one();
    }

    /// Wait up to `budget` for everything queued so far, and any lost-line
    /// report, to be written. False when the budget ran out first.
    pub(crate) fn wait_until_written(&self, budget: Duration) -> bool {
        let (_state, wait) = self
            .queue
            .written
            .wait_timeout_while(self.queue.lock(), budget, |state| {
                state.writing || !state.lines.is_empty() || state.lost > 0
            })
            .unwrap_or_else(PoisonError::into_inner);
        !wait.timed_out()
    }
}

/// The writer thread: take the whole queue, write it with the lock released,
/// repeat. Write errors are dropped; there is nowhere else to report them
/// that could not block as well, and the log file has the lines.
fn write_queued(queue: &Queue, mut terminal: Box<dyn Write + Send>) {
    let mut batch = Vec::new();
    let mut state = queue.lock();
    loop {
        while state.lines.is_empty() && state.lost == 0 {
            if state.closed {
                return;
            }
            state = queue
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        std::mem::swap(&mut batch, &mut state.lines);
        state.bytes = 0;
        let lost = std::mem::take(&mut state.lost);
        state.writing = true;
        drop(state);

        for line in batch.drain(..) {
            let _ = terminal.write_all(line.as_bytes());
        }
        if lost > 0 {
            let _ = terminal.write_all(lost_lines_report(lost).as_bytes());
        }
        let _ = terminal.flush();

        state = queue.lock();
        state.writing = false;
        queue.written.notify_all();
    }
}

/// The line written in place of `lost` lines. It carries no timestamp: the
/// lines around it show when the terminal stopped reading and when it
/// resumed.
pub(crate) fn lost_lines_report(lost: u64) -> String {
    let lines = if lost == 1 { "line" } else { "lines" };
    format!(
        "[staged_lib::app_log][WARN] {lost} log {lines} not written here: the terminal was not \
         reading and the queue was full. The log file has them.\n"
    )
}
