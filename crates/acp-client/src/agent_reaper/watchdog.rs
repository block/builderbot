//! The watchdog process that stops agents when Staged dies.
//!
//! Staged starts it once (its own binary, re-run with [`WATCHDOG_ARG`]) and
//! keeps the write end of a pipe to its stdin, over which it announces every
//! agent process group it starts and stops. The read end ends when Staged's
//! last copy of the write end closes, which the kernel does however Staged
//! goes: a quit, a panic, a signal, SIGKILL, a crash. The watchdog then stops
//! every group still announced and exits.
//!
//! The pipe, rather than watching Staged's pid (kqueue `NOTE_EXIT`), because
//! it carries the registrations too and cannot be fooled by pid reuse; and a
//! separate process because nothing inside Staged runs after SIGKILL. The
//! write end is `O_CLOEXEC` (Rust creates every pipe that way), so no agent
//! inherits it and keeps the read end from ending.
//!
//! The watchdog runs in a session of its own and ignores the terminal and
//! termination signals, so Ctrl-C, a closed terminal or a `kill` meant for
//! Staged cannot take it down first. Its only way out is the pipe ending.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;

use super::{process_tree, GroupKind, WATCHDOG_ARG};

/// How long agents get to exit on SIGTERM once Staged is gone, before
/// SIGKILL.
const WATCHDOG_GRACE: Duration = Duration::from_secs(2);

/// What the watchdog ignores: everything a terminal, a `kill` or a closed
/// pipe would otherwise end it with before Staged's pipe closes.
const IGNORED_SIGNALS: [libc::c_int; 7] = [
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGPIPE,
    libc::SIGTTIN,
    libc::SIGTTOU,
];

/// A running watchdog, as Staged holds it.
pub(super) struct Link {
    child: Child,
    stdin: ChildStdin,
}

impl Link {
    /// Start the watchdog: `program` with [`WATCHDOG_ARG`].
    pub(super) fn spawn(program: &Path) -> io::Result<Self> {
        let mut cmd = Command::new(program);
        cmd.arg(WATCHDOG_ARG);
        Self::spawn_command(cmd)
    }

    /// Start `cmd` as the watchdog, in a session of its own with its stdin
    /// piped from here.
    pub(super) fn spawn_command(mut cmd: Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        // SAFETY: `setsid()` and `signal()` are async-signal-safe and touch
        // nothing else. Ignored dispositions survive `exec`, so the watchdog
        // cannot be taken down by these signals even before it gets to
        // `run_watchdog`.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                for signal in IGNORED_SIGNALS {
                    libc::signal(signal, libc::SIG_IGN);
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("the watchdog's stdin is not piped"))?;
        Ok(Self { child, stdin })
    }

    /// Announce one change.
    pub(super) fn send(&mut self, command: WatchCommand) -> io::Result<()> {
        self.stdin.write_all(command.line().as_bytes())
    }

    /// Whether the watchdog is still running.
    pub(super) fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    #[cfg(test)]
    pub(super) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Close the pipe, as Staged's exit would, and wait for the watchdog.
    #[cfg(test)]
    pub(super) fn close_and_wait(self) -> io::Result<std::process::ExitStatus> {
        let Self { mut child, stdin } = self;
        drop(stdin);
        child.wait()
    }
}

/// One line of the watchdog protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WatchCommand {
    /// Group `pgid` is Staged's: stop it if Staged dies.
    Watch(i32, GroupKind),
    /// Group `pgid` has been stopped by Staged itself.
    Forget(i32),
}

impl WatchCommand {
    fn line(self) -> String {
        match self {
            Self::Watch(pgid, GroupKind::Local) => format!("L {pgid}\n"),
            Self::Watch(pgid, GroupKind::Remote) => format!("R {pgid}\n"),
            Self::Forget(pgid) => format!("U {pgid}\n"),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let (tag, pgid) = line.trim().split_once(' ')?;
        let pgid: i32 = pgid.parse().ok().filter(|&pgid| pgid > 1)?;
        match tag {
            "L" => Some(Self::Watch(pgid, GroupKind::Local)),
            "R" => Some(Self::Watch(pgid, GroupKind::Remote)),
            "U" => Some(Self::Forget(pgid)),
            _ => None,
        }
    }
}

/// Every group the watchdog stops if Staged dies, each with every process it
/// has been seen to have (see [`process_tree::closure`]).
type Watched = BTreeMap<i32, (GroupKind, Vec<process_tree::Proc>)>;

/// How often the watched groups are walked while Staged runs. The walk at
/// Staged's death alone is not enough: an agent notices its stdin close at
/// the same moment the watchdog does and may exit first, and the children it
/// detached (`setsid()`) are re-parented to launchd, where nothing ties them
/// to the agent any more — except an earlier walk. A child detached and
/// orphaned within one interval of Staged's death can still be missed.
const TRACK_INTERVAL: Duration = Duration::from_millis(500);

/// Apply one line of the protocol.
fn apply(groups: &mut Watched, line: &str) {
    match WatchCommand::parse(line) {
        Some(WatchCommand::Watch(pgid, kind)) => {
            groups.insert(pgid, (kind, Vec::new()));
        }
        Some(WatchCommand::Forget(pgid)) => {
            groups.remove(&pgid);
        }
        None => {}
    }
}

/// Remember what every watched group has now, dropping what has gone.
fn track(groups: &mut Watched) {
    if groups.is_empty() {
        return;
    }
    let table = process_tree::snapshot();
    for (pgid, (_, known)) in groups.iter_mut() {
        *known = process_tree::closure(&table, *pgid, known);
    }
}

/// Apply every line of `input` until it ends, walking the groups every
/// [`TRACK_INTERVAL`] meanwhile. Returns what is watched when it ends.
fn watch_until_closed(input: impl BufRead + Send + 'static) -> Watched {
    let groups = std::sync::Arc::new(std::sync::Mutex::new(Watched::new()));
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
    let reader_groups = std::sync::Arc::clone(&groups);
    std::thread::spawn(move || {
        for line in input.lines() {
            let Ok(line) = line else { break };
            apply(&mut lock(&reader_groups), &line);
        }
        let _ = closed_tx.send(());
    });
    while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
        closed_rx.recv_timeout(TRACK_INTERVAL)
    {
        track(&mut lock(&groups));
    }
    let watched = std::mem::take(&mut *lock(&groups));
    watched
}

fn lock(groups: &std::sync::Mutex<Watched>) -> std::sync::MutexGuard<'_, Watched> {
    groups
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The watchdog's `main`: never returns. Call it first thing when the process
/// was started with [`WATCHDOG_ARG`], before anything else runs.
pub fn run_watchdog() -> ! {
    // SAFETY: changing signal dispositions and closing descriptors this
    // process does not use, before any other thread exists.
    unsafe {
        for signal in IGNORED_SIGNALS {
            libc::signal(signal, libc::SIG_IGN);
        }
        // Only stdio is meant to be inherited; anything else that leaked
        // through (a descriptor some library opened without `O_CLOEXEC`) would
        // be held open after Staged is gone.
        let max_fd = libc::sysconf(libc::_SC_OPEN_MAX).clamp(256, 65536) as libc::c_int;
        for fd in 3..max_fd {
            libc::close(fd);
        }
    }

    let groups = watch_until_closed(io::BufReader::new(io::stdin()));
    if !groups.is_empty() {
        let groups: Vec<(i32, GroupKind, Vec<process_tree::Proc>)> = groups
            .into_iter()
            .map(|(pgid, (kind, known))| (pgid, kind, known))
            .collect();
        let signalled = process_tree::reap_blocking(&groups, WATCHDOG_GRACE);
        eprintln!(
            "staged agent reaper: Staged exited; stopped {} agent process group(s) \
             ({signalled} process(es))",
            groups.len()
        );
    }
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_round_trip_through_their_lines() {
        for command in [
            WatchCommand::Watch(4242, GroupKind::Local),
            WatchCommand::Watch(77, GroupKind::Remote),
            WatchCommand::Forget(4242),
        ] {
            assert_eq!(WatchCommand::parse(&command.line()), Some(command));
        }
        // Never a group signal to everything (`kill(-1)`) or to launchd.
        assert_eq!(WatchCommand::parse("L 1"), None);
        assert_eq!(WatchCommand::parse("L 0"), None);
        assert_eq!(WatchCommand::parse("L -5"), None);
        assert_eq!(WatchCommand::parse("X 5"), None);
    }

    #[test]
    fn the_watched_set_is_what_was_announced_and_not_forgotten() {
        let input = "L 100\nR 200\nL 300\nU 100\ngarbage\nL 400\n";
        let mut groups = Watched::new();
        for line in input.lines() {
            apply(&mut groups, line);
        }
        assert_eq!(
            groups
                .into_iter()
                .map(|(pgid, (kind, _))| (pgid, kind))
                .collect::<Vec<_>>(),
            vec![
                (200, GroupKind::Remote),
                (300, GroupKind::Local),
                (400, GroupKind::Local)
            ]
        );
    }
}
