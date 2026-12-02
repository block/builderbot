use std::io::{self, Write};
use std::path::Path;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tauri::test::{mock_builder, mock_context, noop_assets};
use tauri_plugin_log::{Target, TargetKind};

use super::builder;
use super::terminal::{lost_lines_report, QueueLimits, TerminalSink};

/// How long a test waits for something that should take milliseconds. Long,
/// for a loaded machine; reaching it fails the test.
const WAIT: Duration = Duration::from_secs(30);

const NO_LIMITS: QueueLimits = QueueLimits {
    lines: usize::MAX,
    bytes: usize::MAX,
};

/// A terminal that takes nothing until [`start_reading`](Self::start_reading):
/// every write to it blocks, as a write to a full pty does.
#[derive(Clone, Default)]
struct StuckTerminal(Arc<Stuck>);

#[derive(Default)]
struct Stuck {
    state: Mutex<StuckState>,
    changed: Condvar,
}

#[derive(Default)]
struct StuckState {
    reading: bool,
    /// A write has been made, and is blocked unless `reading`.
    write_made: bool,
    taken: Vec<u8>,
}

impl Write for StuckTerminal {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.0.state.lock().unwrap();
        state.write_made = true;
        self.0.changed.notify_all();
        while !state.reading {
            state = self.0.changed.wait(state).unwrap();
        }
        state.taken.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl StuckTerminal {
    /// Returns once the writer thread is inside a write, with the lines it
    /// took from the queue.
    fn wait_for_a_blocked_write(&self) {
        let (_state, wait) = self
            .0
            .changed
            .wait_timeout_while(self.0.state.lock().unwrap(), WAIT, |state| {
                !state.write_made
            })
            .unwrap();
        assert!(!wait.timed_out(), "the writer thread never wrote");
    }

    fn start_reading(&self) {
        self.0.state.lock().unwrap().reading = true;
        self.0.changed.notify_all();
    }

    fn taken(&self) -> String {
        String::from_utf8(self.0.state.lock().unwrap().taken.clone()).unwrap()
    }

    /// The writer thread owns the only other handle and drops it on return.
    fn wait_for_the_writer_to_end(&self) {
        let deadline = Instant::now() + WAIT;
        while Arc::strong_count(&self.0) > 1 {
            assert!(Instant::now() < deadline, "the writer thread never ended");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn log_line(logger: &dyn log::Log, n: usize) {
    logger.log(
        &log::Record::builder()
            .level(log::Level::Info)
            .target("test")
            .args(format_args!("line {n}"))
            .build(),
    );
}

fn lines_of(log_file: &Path) -> Vec<String> {
    std::fs::read_to_string(log_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The app's logger as [`builder`] configures it and the plugin builds it,
/// with a folder for the log directory and a stuck terminal for stdout.
#[test]
fn a_stuck_terminal_holds_no_log_call_and_keeps_no_line_from_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let log_file = dir.path().join("test.log");
    let terminal = StuckTerminal::default();
    let limits = QueueLimits {
        lines: 8,
        bytes: usize::MAX,
    };
    let sink = TerminalSink::spawn(Box::new(terminal.clone()), limits).unwrap();
    let app = mock_builder()
        .build(mock_context(noop_assets()))
        .expect("failed to build mock app");
    let file = Target::new(TargetKind::Folder {
        path: dir.path().to_path_buf(),
        file_name: Some("test".into()),
    });
    let (_plugin, _level, logger) = builder(file, Some(sink.clone()))
        .split(app.handle())
        .unwrap();

    // The writer thread takes line 0 and blocks writing it. The queue is
    // then empty, with room for eight.
    log_line(&*logger, 0);
    terminal.wait_for_a_blocked_write();

    // On another thread, so a log call that waited for the terminal would
    // fail the test and not hang it.
    let (done, logged) = mpsc::channel();
    std::thread::spawn(move || {
        for n in 1..=100 {
            log_line(&*logger, n);
        }
        let _ = done.send(logger);
    });
    let logger = logged
        .recv_timeout(WAIT)
        .expect("a log call waited for the stuck terminal");

    let in_file = lines_of(&log_file);
    assert_eq!(in_file.len(), 101, "the file has every line");
    for (n, line) in in_file.iter().enumerate() {
        assert!(
            line.ends_with(&format!("[test][INFO] line {n}")),
            "line {n} of the file is {line:?}"
        );
    }
    assert_eq!(terminal.taken(), "", "the terminal is still stuck");
    assert!(!sink.wait_until_written(Duration::from_millis(50)));

    terminal.start_reading();
    assert!(sink.wait_until_written(WAIT));
    log_line(&*logger, 101);
    assert!(sink.wait_until_written(WAIT));

    // Lines 0 to 8 as the file has them, the count of the 92 that found the
    // queue full, then the line logged after the terminal read again.
    let in_file = lines_of(&log_file);
    let mut expected = String::new();
    for line in &in_file[..=8] {
        expected.push_str(line);
        expected.push('\n');
    }
    expected.push_str(&lost_lines_report(92));
    expected.push_str(&in_file[101]);
    expected.push('\n');
    assert_eq!(terminal.taken(), expected);
}

#[test]
fn each_threads_lines_reach_the_terminal_in_the_order_it_queued_them() {
    const THREADS: usize = 4;
    const LINES: usize = 200;
    let terminal = StuckTerminal::default();
    terminal.start_reading();
    let sink = TerminalSink::spawn(Box::new(terminal.clone()), NO_LIMITS).unwrap();

    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let sink = &sink;
            scope.spawn(move || {
                for n in 0..LINES {
                    sink.push(format!("{thread} {n}\n"));
                }
            });
        }
    });
    assert!(sink.wait_until_written(WAIT));

    let mut next = [0; THREADS];
    for line in terminal.taken().lines() {
        let (thread, n) = line.split_once(' ').unwrap();
        let thread: usize = thread.parse().unwrap();
        assert_eq!(n.parse::<usize>().unwrap(), next[thread], "in {line:?}");
        next[thread] += 1;
    }
    assert_eq!(next, [LINES; THREADS]);
}

#[test]
fn the_byte_limit_spares_a_line_that_finds_the_queue_empty_and_nothing_follows_a_lost_line() {
    let terminal = StuckTerminal::default();
    let limits = QueueLimits {
        lines: usize::MAX,
        bytes: 10,
    };
    let sink = TerminalSink::spawn(Box::new(terminal.clone()), limits).unwrap();
    sink.push("first\n".into());
    terminal.wait_for_a_blocked_write();

    // Over the limit alone, but the queue is empty.
    sink.push("0123456789abcdef\n".into());
    // Does not fit behind it.
    sink.push("lost\n".into());
    // Would fit a limit counted in lines, but queuing it would put it ahead
    // of the report of the line before it.
    sink.push("\n".into());

    terminal.start_reading();
    assert!(sink.wait_until_written(WAIT));
    assert_eq!(
        terminal.taken(),
        format!("first\n0123456789abcdef\n{}", lost_lines_report(2))
    );
}

#[test]
fn dropping_the_last_sink_writes_what_is_queued_and_ends_the_writer() {
    let terminal = StuckTerminal::default();
    let sink = TerminalSink::spawn(Box::new(terminal.clone()), NO_LIMITS).unwrap();
    let clone = sink.clone();
    sink.push("one\n".into());
    terminal.wait_for_a_blocked_write();
    clone.push("two\n".into());
    drop(sink);
    clone.push("three\n".into());
    drop(clone);

    terminal.start_reading();
    terminal.wait_for_the_writer_to_end();
    assert_eq!(terminal.taken(), "one\ntwo\nthree\n");
}
