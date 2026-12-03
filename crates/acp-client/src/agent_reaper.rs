//! Making sure agent processes never outlive Staged.
//!
//! A local agent is started in a session of its own (`setsid()`, see
//! `AcpDriver::open_connection`), so it has no controlling terminal and
//! cannot take Staged's: an interactive login shell, or any shell the agent
//! starts, would otherwise make itself the terminal's foreground group and get
//! Staged stopped with `SIGTTOU`/`SIGTTIN`. That also takes away the cleanup
//! the terminal used to do — SIGHUP when it closes, SIGINT on Ctrl-C — so
//! every way out of Staged now stops agents explicitly:
//!
//! - **A session ending, and a quit.** [`AgentGroup::stop`] sends the agent's
//!   group and every descendant SIGTERM, waits out a short grace, then
//!   SIGKILLs whatever is left. Dropping an [`AgentGroup`] that was never
//!   stopped SIGKILLs the lot.
//! - **Staged dying any other way** — a panic, a signal, SIGKILL, a crash.
//!   Every group is announced to a watchdog process (see [`watchdog`]) that
//!   stops whatever is still announced when Staged's end of a pipe closes.
//!   macOS has no `PR_SET_PDEATHSIG`, and an agent noticing its stdin close
//!   says nothing about the tool shells and MCP servers it started.
//! - **No watchdog** (it failed to start, or was killed and could not be
//!   restarted): [`reap_now_if_unwatched`] does the same in process, for the
//!   exits Staged still sees.
//!
//! Remote (Blox) proxies are registered too, as [`GroupKind::Remote`]: on
//! Staged's death they are SIGKILLed, never interrupted — SIGINT to the
//! `blox acp` proxy stops the remote agent along with every turn on it, and a
//! quit leaves remote turns running (see `SessionRegistry::detach`). Their
//! ordinary teardown stays with the driver.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

#[cfg(unix)]
mod process_tree;
#[cfg(unix)]
mod watchdog;

#[cfg(unix)]
pub use watchdog::run_watchdog;

/// The argument that turns Staged's binary into the watchdog: `main` hands
/// over to [`run_watchdog`] when it is the first argument.
pub const WATCHDOG_ARG: &str = "--staged-agent-reaper";

/// How a group is stopped once Staged is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GroupKind {
    /// A local agent: SIGTERM, a grace, then SIGKILL.
    Local,
    /// A remote proxy: SIGKILL only, so its remote agent keeps running.
    Remote,
}

/// How often the watchdog may be restarted after it went away under a
/// running Staged, before the in-process fallback is all that is left.
const MAX_WATCHDOG_RESTARTS: u32 = 3;

#[derive(Default)]
struct State {
    /// Every group currently Staged's.
    groups: BTreeMap<i32, GroupKind>,
    #[cfg(unix)]
    watchdog: Option<watchdog::Link>,
    /// What [`start_watchdog`] was given, to restart it from.
    program: Option<PathBuf>,
    restarts: u32,
}

static STATE: Mutex<State> = Mutex::new(State {
    groups: BTreeMap::new(),
    #[cfg(unix)]
    watchdog: None,
    program: None,
    restarts: 0,
});

fn state() -> MutexGuard<'static, State> {
    // A panic while holding it leaves nothing half-done worth refusing.
    STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl State {
    /// Tell the watchdog, restarting it (and telling the new one everything)
    /// if it has gone.
    #[cfg(unix)]
    fn announce(&mut self, command: watchdog::WatchCommand) {
        let Some(link) = self.watchdog.as_mut() else {
            return;
        };
        let Err(error) = link.send(command) else {
            return;
        };
        log::warn!("The agent reaper watchdog stopped listening ({error}); restarting it");
        self.watchdog = None;
        self.restart_watchdog();
    }

    #[cfg(unix)]
    fn restart_watchdog(&mut self) {
        if self.restarts >= MAX_WATCHDOG_RESTARTS {
            log::warn!(
                "Not restarting the agent reaper watchdog again; agents will only be stopped \
                 on exits Staged sees"
            );
            return;
        }
        let Some(program) = self.program.clone() else {
            return;
        };
        self.restarts += 1;
        match watchdog::Link::spawn(&program) {
            Ok(link) => {
                self.watchdog = Some(link);
                self.replay();
            }
            Err(error) => log::warn!("Failed to restart the agent reaper watchdog: {error}"),
        }
    }

    /// Announce every current group to a freshly started watchdog.
    #[cfg(unix)]
    fn replay(&mut self) {
        let groups: Vec<(i32, GroupKind)> = self.groups.iter().map(|(&g, &k)| (g, k)).collect();
        for (pgid, kind) in groups {
            self.announce(watchdog::WatchCommand::Watch(pgid, kind));
        }
    }

    #[cfg(unix)]
    fn watchdog_running(&mut self) -> bool {
        self.watchdog
            .as_mut()
            .is_some_and(watchdog::Link::is_running)
    }
}

/// Start the watchdog that stops agents if Staged dies: `program` (Staged's
/// own binary) run with [`WATCHDOG_ARG`]. Call once, early; groups registered
/// before it starts are announced to it.
pub fn start_watchdog(program: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let link = watchdog::Link::spawn(program)?;
        let mut state = state();
        state.program = Some(program.to_path_buf());
        state.watchdog = Some(link);
        state.replay();
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = program;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the agent reaper watchdog needs Unix",
        ))
    }
}

/// Whether the watchdog is running, so an unseen death of Staged would still
/// stop its agents.
pub fn watchdog_running() -> bool {
    #[cfg(unix)]
    {
        state().watchdog_running()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Stop every registered agent group now, blocking, unless the watchdog is
/// running and will do it once this process is gone. For the exits Staged
/// sees (the end of shutdown, a fatal panic) when it may have no watchdog.
/// Local groups get up to `grace` between SIGTERM and SIGKILL. Returns
/// whether it reaped anything.
pub fn reap_now_if_unwatched(grace: Duration) -> bool {
    #[cfg(unix)]
    {
        let groups: Vec<(i32, GroupKind, Vec<process_tree::Proc>)> = {
            let mut state = state();
            if state.watchdog_running() {
                return false;
            }
            state
                .groups
                .iter()
                .map(|(&g, &k)| (g, k, Vec::new()))
                .collect()
        };
        if groups.is_empty() {
            return false;
        }
        process_tree::reap_blocking(&groups, grace);
        true
    }
    #[cfg(not(unix))]
    {
        let _ = grace;
        false
    }
}

/// One agent (or proxy) process group this Staged started, registered with
/// the watchdog for as long as it lives. The group's id is the leader's pid:
/// local agents lead a session of their own, remote proxies a group.
pub(crate) struct AgentGroup {
    pgid: Option<i32>,
    kind: GroupKind,
    /// Stopped already: nothing left for `Drop` to kill.
    stopped: bool,
}

impl AgentGroup {
    /// Register the group a just-spawned local agent leads.
    pub(crate) fn local(pid: Option<u32>) -> Self {
        Self::register(pid, GroupKind::Local)
    }

    /// Register the group a just-spawned remote proxy leads.
    pub(crate) fn remote(pid: Option<u32>) -> Self {
        Self::register(pid, GroupKind::Remote)
    }

    fn register(pid: Option<u32>, kind: GroupKind) -> Self {
        let pgid = pid
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|&pgid| pgid > 1);
        if let Some(pgid) = pgid {
            let mut state = state();
            state.groups.insert(pgid, kind);
            #[cfg(unix)]
            state.announce(watchdog::WatchCommand::Watch(pgid, kind));
        }
        Self {
            pgid,
            kind,
            stopped: false,
        }
    }

    /// Stop a local agent and everything it started: SIGTERM to its group
    /// and every descendant, up to `grace` for them to go, then SIGKILL to
    /// whatever is left — the SIGKILL goes out even when the agent exited in
    /// time, for the descendants that did not. Reaps `child`.
    pub(crate) async fn stop(&mut self, child: &mut tokio::process::Child, grace: Duration) {
        #[cfg(unix)]
        if let (Some(pgid), GroupKind::Local) = (self.pgid, self.kind) {
            let tracked = process_tree::group_and_descendants(&process_tree::snapshot(), pgid);
            process_tree::signal_group_and(pgid, &tracked, libc::SIGTERM);
            let deadline = tokio::time::Instant::now() + grace;
            loop {
                // Reap the agent as soon as it goes, so it is not counted as
                // running in its group as a zombie.
                let _ = child.try_wait();
                let table = process_tree::snapshot();
                if !process_tree::any_running(&table, pgid, &tracked)
                    || tokio::time::Instant::now() >= deadline
                {
                    let targets = process_tree::closure(&table, pgid, &tracked);
                    process_tree::signal_group_and(pgid, &targets, libc::SIGKILL);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            self.stopped = true;
        }
        #[cfg(not(unix))]
        let _ = grace;
        let _ = child.kill().await;
    }

    #[cfg(test)]
    pub(crate) fn pgid(&self) -> Option<i32> {
        self.pgid
    }
}

impl Drop for AgentGroup {
    fn drop(&mut self) {
        let Some(pgid) = self.pgid else {
            return;
        };
        // A local agent dropped without `stop` (an error path between spawn
        // and the connection) still takes everything it started with it.
        // Remote proxies have their own teardown, which has already run.
        #[cfg(unix)]
        if self.kind == GroupKind::Local && !self.stopped {
            process_tree::kill_now(pgid);
        }
        let mut state = state();
        state.groups.remove(&pgid);
        #[cfg(unix)]
        state.announce(watchdog::WatchCommand::Forget(pgid));
    }
}

#[cfg(all(test, unix))]
mod tests;
