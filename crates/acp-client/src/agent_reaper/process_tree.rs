//! Finding and signalling everything an agent process group started.
//!
//! A local agent is a session leader (see [`super`]), so its process group id
//! is its pid and everything it starts lands in that group — unless something
//! moves itself out: Node's `spawn(..., { detached: true })` calls `setsid()`,
//! and an MCP server or tool runner may do the same. A group signal misses
//! those, so the group is widened with every descendant of its members, found
//! by walking parent links in a snapshot of the process table. The walk only
//! sees descendants whose ancestors are still alive, so it is taken *before*
//! anything is signalled: once the agent dies, its detached children are
//! re-parented to launchd and look like nobody's.
//!
//! Each process found is remembered with its start time, and a later signal
//! goes to it only while a process with that pid *and* that start time
//! exists, so a pid recycled in between is never hit.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::GroupKind;

/// One row of the process table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Proc {
    pub(super) pid: i32,
    pub(super) ppid: i32,
    pub(super) pgid: i32,
    /// Opaque start time; only compared for equality.
    pub(super) start: u64,
    pub(super) zombie: bool,
}

/// How often a reap re-reads the process table while waiting out its grace.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// The current process table. Empty when it cannot be read, which leaves the
/// group signals to do the work on their own.
#[cfg(target_os = "macos")]
pub(super) fn snapshot() -> Vec<Proc> {
    use std::mem::size_of;

    let mut capacity = 2048usize;
    let pids = loop {
        let mut pids: Vec<libc::pid_t> = vec![0; capacity];
        let Ok(bytes) = libc::c_int::try_from(capacity * size_of::<libc::pid_t>()) else {
            return Vec::new();
        };
        // SAFETY: the buffer holds `capacity` pids, and `bytes` says so.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        let Ok(count) = usize::try_from(count) else {
            return Vec::new();
        };
        // A full buffer may have been cut short; ask again with more room.
        if count < capacity {
            pids.truncate(count);
            break pids;
        }
        capacity *= 2;
    };

    let info_size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .filter_map(|pid| {
            // SAFETY: an all-zero `proc_bsdinfo` is a valid value (plain
            // integers and byte arrays), and the call writes at most
            // `info_size` bytes into it.
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let written = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    info_size,
                )
            };
            (written == info_size).then(|| Proc {
                pid,
                ppid: info.pbi_ppid as i32,
                pgid: info.pbi_pgid as i32,
                start: info.pbi_start_tvsec.wrapping_mul(1_000_000) ^ info.pbi_start_tvusec,
                zombie: info.pbi_status == libc::SZOMB,
            })
        })
        .collect()
}

/// The current process table, from `/proc`.
#[cfg(target_os = "linux")]
pub(super) fn snapshot() -> Vec<Proc> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            parse_linux_stat(pid, &stat)
        })
        .collect()
}

/// One `/proc/<pid>/stat` line. The command name is parenthesised and may hold
/// spaces and parentheses itself, so fields are counted from the last `)`.
#[cfg(any(target_os = "linux", test))]
fn parse_linux_stat(pid: i32, stat: &str) -> Option<Proc> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state(0) ppid(1) pgrp(2) session(3) ... starttime(19).
    Some(Proc {
        pid,
        ppid: fields.get(1)?.parse().ok()?,
        pgid: fields.get(2)?.parse().ok()?,
        start: fields.get(19)?.parse().ok()?,
        zombie: *fields.first()? == "Z",
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn snapshot() -> Vec<Proc> {
    Vec::new()
}

/// Every process in group `pgid`, plus every descendant of one, wherever its
/// own group or session now is. Never this process, nor pid 1.
pub(super) fn group_and_descendants(table: &[Proc], pgid: i32) -> Vec<Proc> {
    closure(table, pgid, &[])
}

/// [`group_and_descendants`], widened with whatever of `known` (processes
/// seen in an earlier walk) is still the same process, and their
/// descendants: a detached child whose parent has since exited has been
/// re-parented to launchd, and only an earlier walk can still tie it to the
/// group.
pub(super) fn closure(table: &[Proc], pgid: i32, known: &[Proc]) -> Vec<Proc> {
    let own_pid = std::process::id() as i32;
    let mut children: HashMap<i32, Vec<&Proc>> = HashMap::new();
    for proc in table {
        children.entry(proc.ppid).or_default().push(proc);
    }
    let mut found: Vec<Proc> = Vec::new();
    let mut seen: HashSet<i32> = HashSet::new();
    let mut queue: Vec<&Proc> = table
        .iter()
        .filter(|row| {
            row.pgid == pgid
                || known
                    .iter()
                    .any(|proc| proc.pid == row.pid && proc.start == row.start)
        })
        .collect();
    while let Some(proc) = queue.pop() {
        if proc.pid <= 1 || proc.pid == own_pid || !seen.insert(proc.pid) {
            continue;
        }
        found.push(*proc);
        if let Some(kids) = children.get(&proc.pid) {
            queue.extend(kids.iter().copied());
        }
    }
    found
}

/// Whether `proc` (the same process, not just the same pid) is alive in
/// `table`.
fn still_running(table: &[Proc], proc: &Proc) -> bool {
    table
        .iter()
        .any(|row| row.pid == proc.pid && row.start == proc.start && !row.zombie)
}

/// Whether anything of group `pgid` — a member, or one of `tracked` — is still
/// running.
pub(super) fn any_running(table: &[Proc], pgid: i32, tracked: &[Proc]) -> bool {
    table.iter().any(|row| row.pgid == pgid && !row.zombie)
        || tracked.iter().any(|proc| still_running(table, proc))
}

/// Send `signal` to group `pgid` and to every process in `targets` outside it
/// (the group signal already reaches the rest).
pub(super) fn signal_group_and(pgid: i32, targets: &[Proc], signal: libc::c_int) {
    if pgid > 1 {
        // SAFETY: plain syscall. ESRCH (an empty group) is the expected outcome
        // once everything is gone.
        unsafe { libc::kill(-pgid, signal) };
    }
    for proc in targets.iter().filter(|proc| proc.pgid != pgid) {
        // SAFETY: plain syscall, to a pid seen alive with this start time
        // moments ago.
        unsafe { libc::kill(proc.pid, signal) };
    }
}

/// SIGKILL group `pgid` and everything it started, now. Remote proxies are
/// only ever stopped this way here (see [`GroupKind::Remote`]).
pub(super) fn kill_now(pgid: i32) {
    let table = snapshot();
    let targets = group_and_descendants(&table, pgid);
    signal_group_and(pgid, &targets, libc::SIGKILL);
}

/// Stop every group in `groups` and everything they started, blocking: local
/// groups get SIGTERM, up to `grace` to go, then SIGKILL; remote groups get
/// SIGKILL straight away. Each group comes with the processes earlier walks
/// found in it (see [`closure`]). Returns how many processes were signalled
/// at first.
pub(super) fn reap_blocking(groups: &[(i32, GroupKind, Vec<Proc>)], grace: Duration) -> usize {
    let table = snapshot();
    let tracked: Vec<(i32, GroupKind, Vec<Proc>)> = groups
        .iter()
        .map(|(pgid, kind, known)| {
            let (pgid, kind) = (*pgid, *kind);
            let targets = closure(&table, pgid, known);
            let signal = match kind {
                GroupKind::Local => libc::SIGTERM,
                GroupKind::Remote => libc::SIGKILL,
            };
            signal_group_and(pgid, &targets, signal);
            (pgid, kind, targets)
        })
        .collect();
    let signalled = tracked.iter().map(|(_, _, targets)| targets.len()).sum();

    let deadline = Instant::now() + grace;
    let mut table = snapshot();
    while Instant::now() < deadline
        && tracked
            .iter()
            .any(|(pgid, _, targets)| any_running(&table, *pgid, targets))
    {
        std::thread::sleep(POLL_INTERVAL);
        table = snapshot();
    }
    for (pgid, _, targets) in &tracked {
        let targets = closure(&table, *pgid, targets);
        signal_group_and(*pgid, &targets, libc::SIGKILL);
    }
    signalled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: i32, ppid: i32, pgid: i32) -> Proc {
        Proc {
            pid,
            ppid,
            pgid,
            start: pid as u64 * 10,
            zombie: false,
        }
    }

    #[test]
    fn descendants_that_left_the_group_are_still_found() {
        let table = [
            proc(1, 0, 1),
            proc(100, 50, 100),  // the agent, a session leader
            proc(101, 100, 100), // its CLI child
            proc(200, 101, 200), // a detached bash tool (own session)
            proc(201, 200, 200), // that tool's child
            proc(300, 50, 300),  // unrelated sibling of the agent
            proc(301, 1, 100),   // a group member re-parented to launchd
            proc(302, 301, 302), // and its detached child
        ];
        let mut pids: Vec<i32> = group_and_descendants(&table, 100)
            .iter()
            .map(|proc| proc.pid)
            .collect();
        pids.sort_unstable();
        assert_eq!(pids, vec![100, 101, 200, 201, 301, 302]);
    }

    #[test]
    fn processes_seen_earlier_are_still_found_after_their_parent_exited() {
        // The agent (100) has exited; its detached child (200) was re-parented
        // to launchd, and only an earlier walk knows it was the agent's.
        let table = [
            proc(1, 0, 1),
            proc(200, 1, 200),
            proc(201, 200, 200),
            proc(300, 1, 300),
        ];
        let known = [proc(200, 100, 200)];
        let mut pids: Vec<i32> = closure(&table, 100, &known)
            .iter()
            .map(|proc| proc.pid)
            .collect();
        pids.sort_unstable();
        assert_eq!(pids, vec![200, 201]);
        assert!(group_and_descendants(&table, 100).is_empty());
    }

    #[test]
    fn running_ignores_zombies_and_recycled_pids() {
        let tracked = [proc(200, 100, 200)];
        let mut zombie = proc(100, 50, 100);
        zombie.zombie = true;
        assert!(!any_running(&[zombie], 100, &tracked));
        // pid 200 is back, but as a different process.
        let mut recycled = proc(200, 1, 999);
        recycled.start += 1;
        assert!(!any_running(&[recycled], 100, &tracked));
        assert!(any_running(&[proc(200, 1, 200)], 100, &tracked));
        assert!(closure(&[recycled], 100, &tracked).is_empty());
    }

    #[test]
    fn linux_stat_lines_are_read_past_awkward_names() {
        let stat = "4242 (we(i)rd name) S 17 4242 4242 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 \
                    98765 0 0";
        assert_eq!(
            parse_linux_stat(4242, stat),
            Some(Proc {
                pid: 4242,
                ppid: 17,
                pgid: 4242,
                start: 98765,
                zombie: false,
            })
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_snapshot_sees_this_process() {
        let own = std::process::id() as i32;
        let table = snapshot();
        let row = table
            .iter()
            .find(|proc| proc.pid == own)
            .expect("this process is listed");
        // SAFETY: plain syscalls.
        assert_eq!(row.ppid, unsafe { libc::getppid() });
        assert_eq!(row.pgid, unsafe { libc::getpgrp() });
        assert!(!row.zombie);
    }
}
