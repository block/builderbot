//! Writing a worktree's refreshed index back.
//!
//! The git state builds read with `--no-optional-locks`
//! (`state::NO_OPTIONAL_LOCKS`), so nothing they refresh is kept. A plain
//! `git status` keeps it, and holds `.git/index.lock` while it collects. A
//! rebase that starts in the worktree meanwhile fails on that lock, so this
//! is only for a moment when nothing can be starting there.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::cli::{self, GitError};

/// How far into the next second [`refresh_worktree_index`] waits. The second
/// has to be the next one by the filesystem's clock, which stamps a file
/// with the time of the last timer tick on Linux: up to 10 ms behind.
const PAST_THE_SECOND: Duration = Duration::from_millis(20);

/// Refresh the index of `worktree` and write it back, with a `git status`
/// that is allowed its lock: the stat information of the tracked files, and
/// the fsmonitor token when `core.fsmonitor` is on. The reads that follow
/// then start from an index that agrees with the files.
///
/// The index is written in a later second than the files were. git takes
/// an entry whose file is not older than the index, in whole seconds, for
/// one that may have changed since ("racily clean"), and compares that
/// file's content on every read. A checkout writes its files and its index
/// in the same second, so a worktree that was just made is in that state,
/// and an index written back in that second leaves it there. So this first
/// waits for the next second to start, which is at most
/// 1 s + [`PAST_THE_SECOND`]. The files are taken to be written by now: the
/// caller's `git worktree add` has returned, and its hooks with it.
///
/// The status runs with the lite env, so the setup that calls this does not
/// wait for a login shell to start in a worktree that has no captured env
/// yet (`cli::run` would: 9 to 30 s, see `cli::CAPTURED_ENV_READ_BOUND`).
/// What the lite env cannot do is left as it was. A tracked file behind a
/// clean filter that is only on the login shell's `PATH` reads as changed
/// and its entry is not refreshed, and where that filter is `required`, or
/// the lite env's git cannot read the repository, the status fails and
/// nothing is written. The state builds compare such files on each read, as
/// they would with no refresh.
///
/// Untracked files are left out. Looking for them is the slow part of a
/// status, and nothing about them is kept in the index for the scopes the
/// state builds read with.
///
/// This holds `.git/index.lock` while the status runs. The caller has to
/// know that no pipeline, session or command of the app can start in
/// `worktree` until it returns. `branches::create_and_link_worktree` is the
/// one caller: it has not linked the worktree to its branch yet.
pub fn refresh_worktree_index(worktree: &Path) -> Result<(), GitError> {
    wait_for_the_next_second();
    cli::run_lite(
        worktree,
        &["status", "--porcelain=1", "--untracked-files=no"],
    )
    .map(|_| ())
}

fn wait_for_the_next_second() {
    let into_this_second = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(Duration::ZERO, |now| {
            Duration::from_nanos(now.subsec_nanos().into())
        });
    std::thread::sleep(Duration::from_secs(1) - into_this_second + PAST_THE_SECOND);
}
