//! End-to-end checks with real processes: a fake agent that leads a session
//! of its own, like a real local agent, and starts the kinds of descendants
//! real ones do.

use super::process_tree::{kill_now, snapshot};
use super::watchdog::{Link, WatchCommand};
use super::*;

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

/// Set in the environment of the test binary re-run as the watchdog.
const WATCHDOG_ENTRY_ENV: &str = "ACP_CLIENT_TEST_RUN_AGENT_REAPER";

/// Not a test: the entry point the watchdog test re-runs this binary into.
#[test]
fn watchdog_entry() {
    if std::env::var_os(WATCHDOG_ENTRY_ENV).is_some() {
        run_watchdog();
    }
}

/// The fake agent. `$1` is a file it writes one pid per line to, in no
/// particular order:
/// - a plain group member, which honours SIGTERM;
/// - a group member that ignores SIGTERM;
/// - a detached child (`setsid()`, as Node's `detached: true` does) that
///   ignores SIGTERM, and that child's own child;
/// - the leader itself, which ignores SIGTERM too.
const FAKE_AGENT: &str = r#"
out="$1"
sh -c 'echo $$ >> "$0"; exec sleep 300' "$out" &
sh -c 'trap "" TERM; echo $$ >> "$0"; exec sleep 300' "$out" &
perl -e '
  use POSIX ();
  POSIX::setsid();
  $SIG{TERM} = "IGNORE";
  open(my $fh, ">>", $ARGV[0]) or die; $fh->autoflush(1);
  print $fh "$$\n";
  my $kid = fork();
  if ($kid == 0) { print $fh "$$\n"; close $fh; exec "sleep", "300"; }
  close $fh;
  sleep 300;
' "$out" &
sleep 0.2
trap '' TERM
echo $$ >> "$out"
wait
"#;

/// How many pids [`FAKE_AGENT`] reports.
const FAKE_AGENT_PIDS: usize = 5;

struct FakeAgent {
    pids: Vec<i32>,
    leader: i32,
    pid_file: PathBuf,
}

impl FakeAgent {
    /// The command, started the way the driver starts a local agent.
    fn command() -> (std::process::Command, PathBuf) {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let pid_file = std::env::temp_dir().join(format!(
            "acp-client-agent-reaper-{}-{}.pids",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&pid_file);
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", FAKE_AGENT, "fake-agent"])
            .arg(&pid_file)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // SAFETY: async-signal-safe calls only. SIGTERM is reset in case the
        // test runner was started with it ignored.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                Ok(())
            });
        }
        (cmd, pid_file)
    }

    /// Wait for every pid to be reported. `leader` is the pid spawned.
    fn wait_for_pids(pid_file: PathBuf, leader: u32) -> Self {
        let leader = leader as i32;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pids: Vec<i32> = std::fs::read_to_string(&pid_file)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.trim().parse().ok())
                .collect();
            if pids.len() >= FAKE_AGENT_PIDS {
                assert!(pids.contains(&leader), "{leader} is among {pids:?}");
                return Self {
                    pids,
                    leader,
                    pid_file,
                };
            }
            assert!(
                Instant::now() < deadline,
                "the fake agent reported only {pids:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn leader(&self) -> i32 {
        self.leader
    }

    fn running(&self) -> Vec<i32> {
        let table = snapshot();
        self.pids
            .iter()
            .copied()
            .filter(|&pid| table.iter().any(|row| row.pid == pid && !row.zombie))
            .collect()
    }

    fn wait_until_all_gone(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let running = self.running();
            if running.is_empty() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "still running after 10 s: {running:?} (of {:?})",
                self.pids
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for FakeAgent {
    fn drop(&mut self) {
        // Whatever a failing test left behind, the same way the code under
        // test would have stopped it.
        let leader = self.leader();
        if !self.running().is_empty() {
            kill_now(leader);
            for &pid in &self.pids {
                // SAFETY: plain syscall.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let _ = std::fs::remove_file(&self.pid_file);
    }
}

fn registered(pgid: i32) -> bool {
    state().groups.contains_key(&pgid)
}

#[tokio::test]
async fn stopping_a_local_agent_takes_every_descendant_with_it() {
    let (cmd, pid_file) = FakeAgent::command();
    let mut child = tokio::process::Command::from(cmd)
        .spawn()
        .expect("sh spawns");
    let mut group = AgentGroup::local(child.id());
    let agent = FakeAgent::wait_for_pids(pid_file, child.id().expect("running"));
    assert_eq!(group.pgid(), Some(agent.leader()));
    assert!(registered(agent.leader()));
    assert_eq!(agent.running().len(), FAKE_AGENT_PIDS);

    let started = Instant::now();
    group.stop(&mut child, Duration::from_millis(300)).await;
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "SIGTERM-ignoring processes got the grace first"
    );
    assert!(child.try_wait().expect("waitable").is_some(), "reaped");
    agent.wait_until_all_gone();

    drop(group);
    assert!(!registered(agent.leader()));
}

#[test]
fn dropping_an_unstopped_local_agent_kills_every_descendant() {
    let (mut cmd, pid_file) = FakeAgent::command();
    let mut child = cmd.spawn().expect("sh spawns");
    let group = AgentGroup::local(Some(child.id()));
    let agent = FakeAgent::wait_for_pids(pid_file, child.id());
    assert_eq!(agent.running().len(), FAKE_AGENT_PIDS);

    drop(group);
    let _ = child.wait();
    agent.wait_until_all_gone();
    assert!(!registered(agent.leader()));
}

/// What [`reap_now_if_unwatched`] runs, on this test's group alone: the
/// global registry also holds the groups of driver tests running alongside.
#[test]
fn the_blocking_reap_stops_every_descendant() {
    let (mut cmd, pid_file) = FakeAgent::command();
    let mut child = cmd.spawn().expect("sh spawns");
    let agent = FakeAgent::wait_for_pids(pid_file, child.id());

    let signalled = super::process_tree::reap_blocking(
        &[(agent.leader(), GroupKind::Local, Vec::new())],
        Duration::from_millis(200),
    );
    assert_eq!(signalled, FAKE_AGENT_PIDS);
    let _ = child.wait();
    agent.wait_until_all_gone();
}

/// The watchdog is this test binary re-run into [`watchdog_entry`].
fn spawn_test_watchdog() -> Link {
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("test binary"));
    cmd.args([
        "agent_reaper::tests::watchdog_entry",
        "--exact",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(WATCHDOG_ENTRY_ENV, "1");
    Link::spawn_command(cmd).expect("the watchdog starts")
}

#[test]
fn the_watchdog_stops_watched_groups_when_its_pipe_closes_and_spares_forgotten_ones() {
    let mut link = spawn_test_watchdog();

    let (mut watched_cmd, watched_pids) = FakeAgent::command();
    let mut watched_child = watched_cmd.spawn().expect("sh spawns");
    let (mut forgotten_cmd, forgotten_pids) = FakeAgent::command();
    let mut forgotten_child = forgotten_cmd.spawn().expect("sh spawns");
    let watched = FakeAgent::wait_for_pids(watched_pids, watched_child.id());
    let forgotten = FakeAgent::wait_for_pids(forgotten_pids, forgotten_child.id());

    link.send(WatchCommand::Watch(watched.leader(), GroupKind::Local))
        .expect("sent");
    link.send(WatchCommand::Watch(forgotten.leader(), GroupKind::Local))
        .expect("sent");
    link.send(WatchCommand::Forget(forgotten.leader()))
        .expect("sent");
    // Still running while Staged is: nothing is stopped early.
    std::thread::sleep(Duration::from_millis(200));
    assert!(link.is_running());
    assert_eq!(watched.running().len(), FAKE_AGENT_PIDS);

    // The watchdog is in a session of its own.
    let watchdog_pid = link.pid() as i32;
    // SAFETY: plain syscall.
    assert_eq!(unsafe { libc::getsid(watchdog_pid) }, watchdog_pid);

    let status = link.close_and_wait().expect("the watchdog exits");
    assert!(status.success(), "{status:?}");
    let _ = watched_child.wait();
    watched.wait_until_all_gone();
    assert_eq!(
        forgotten.running().len(),
        FAKE_AGENT_PIDS,
        "a forgotten group is left alone"
    );

    kill_now(forgotten.leader());
    let _ = forgotten_child.wait();
    forgotten.wait_until_all_gone();
}

#[test]
fn the_watchdog_ignores_termination_signals() {
    let link = spawn_test_watchdog();
    let pid = link.pid() as i32;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: plain syscall.
        unsafe { libc::kill(pid, signal) };
    }
    std::thread::sleep(Duration::from_millis(200));
    let mut link = link;
    assert!(link.is_running(), "survived SIGINT, SIGTERM and SIGHUP");
    let status = link.close_and_wait().expect("the watchdog exits");
    assert!(status.success(), "{status:?}");
}

/// The race the watchdog's tracking is for: an agent notices Staged's death
/// (its stdin closing) as soon as the watchdog does and exits, and the child
/// it detached is re-parented to launchd before the watchdog walks the tree.
/// Only an earlier walk still ties that child to the agent.
#[test]
fn the_watchdog_stops_detached_children_the_agent_left_behind_before_staged_died() {
    let mut link = spawn_test_watchdog();
    let (mut cmd, pid_file) = FakeAgent::command();
    let mut child = cmd.spawn().expect("sh spawns");
    let agent = FakeAgent::wait_for_pids(pid_file, child.id());
    link.send(WatchCommand::Watch(agent.leader(), GroupKind::Local))
        .expect("sent");
    // Long enough for the watchdog to have walked the group.
    std::thread::sleep(Duration::from_millis(1500));

    // The agent and its group go first, leaving the detached pair orphaned.
    // SAFETY: plain syscall.
    unsafe { libc::kill(-agent.leader(), libc::SIGKILL) };
    let _ = child.wait();
    let deadline = Instant::now() + Duration::from_secs(10);
    while agent.running().len() != 2 {
        assert!(
            Instant::now() < deadline,
            "only the detached pair should be left: {:?}",
            agent.running()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let orphaned = snapshot();
    assert!(
        agent.running().iter().all(|pid| orphaned
            .iter()
            .any(|row| row.pid == *pid && row.pgid != agent.leader())),
        "what is left is outside the agent's group"
    );

    let status = link.close_and_wait().expect("the watchdog exits");
    assert!(status.success(), "{status:?}");
    agent.wait_until_all_gone();
}
