//! The git state builds are display reads, and must not take
//! `.git/index.lock`: a pipeline's `git rebase` that starts while a card's
//! `git status` holds the lock fails with "Unable to create
//! '.../index.lock': File exists" (see `state::NO_OPTIONAL_LOCKS`). What
//! they refresh is written back by `refresh_worktree_index`, at a moment
//! nothing can start in the worktree.

use super::cli::{self, EnvSource};
use super::index_refresh::refresh_worktree_index;
use super::state::{
    compute_branch_git_state_batched, compute_local_branch_git_state, BranchGitState, FetchMode,
    WorktreeStatusScope,
};
use super::strip_git_env;
use crate::test_utils::TempGitRepo;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

/// The per-command build a local project's card runs.
fn local_state(repo: &Path, branch: &str, scope: WorktreeStatusScope) -> BranchGitState {
    compute_local_branch_git_state(
        repo,
        branch,
        branch,
        "main",
        FetchMode::Never,
        scope,
        EnvSource::Lite,
    )
}

/// The one-script build a workspace's card runs, through a local `sh` the
/// way `branches::run_workspace_shell` runs it (`sh -c <script> _ <args…>`).
fn batched_state(repo: &Path, branch: &str, scope: WorktreeStatusScope) -> BranchGitState {
    let repo_str = repo.to_str().unwrap();
    compute_branch_git_state_batched(
        &format!("{repo_str}#{branch}#lock-test"),
        |script: &str, args: &[&str]| {
            let mut command = Command::new("sh");
            command.arg("-c").arg(script).arg("_").args(args);
            strip_git_env(&mut command);
            let output = command.output().map_err(|e| e.to_string())?;
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).into_owned());
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        },
        repo_str,
        branch,
        "main",
        FetchMode::Never,
        scope,
    )
}

/// What tells one index file from the one a `git status` replaced it with:
/// git writes `index.lock` and renames it over `index`, so the inode
/// changes.
fn index_identity(repo: &Path) -> (u64, u64, SystemTime) {
    let meta = fs::metadata(repo.join(".git/index")).unwrap();
    (meta.ino(), meta.len(), meta.modified().unwrap())
}

/// A repository whose index has stale stat info for a tracked file: the
/// file's mtime moved and its content did not. A `git status` that holds the
/// index lock refreshes the entry and writes the index back.
fn repo_with_stale_index_stat() -> TempGitRepo {
    let repo = TempGitRepo::new();
    repo.write_file("tracked.txt", "tracked\n");
    repo.commit("base");
    let file = fs::File::options()
        .write(true)
        .open(repo.path().join("tracked.txt"))
        .unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    repo
}

/// Neither build writes the index, in either scope. The last step is the
/// control: the same `git status` without the option does replace it, so
/// the builds above were given an index a locking read would have written.
#[test]
fn state_builds_do_not_write_the_index() {
    let repo = repo_with_stale_index_stat();
    let before = index_identity(repo.path());

    for scope in [WorktreeStatusScope::Indexed, WorktreeStatusScope::Full] {
        let local = local_state(repo.path(), "main", scope);
        assert!(!local.worktree.dirty, "{scope:?}: {:?}", local.worktree);
        assert_eq!(
            index_identity(repo.path()),
            before,
            "the per-command build wrote the index ({scope:?})"
        );

        let batched = batched_state(repo.path(), "main", scope);
        assert!(!batched.worktree.dirty, "{scope:?}: {:?}", batched.worktree);
        assert_eq!(
            index_identity(repo.path()),
            before,
            "the batched script wrote the index ({scope:?})"
        );
    }

    repo.run_git(&["status", "--porcelain=1", "--untracked-files=no"]);
    assert_ne!(
        index_identity(repo.path()),
        before,
        "a plain `git status` no longer writes a stale index back, so this test shows nothing"
    );
}

const UNTRACKED_FILES: usize = 2000;
const REBASES: usize = 40;

/// The reproduction: a card's git state build in a loop beside a pipeline's
/// rebases of the same worktree. Without the option, the build's `git
/// status` holds `index.lock` for as long as it takes to walk the untracked
/// files, and a rebase that starts meanwhile fails at once with "Unable to
/// create '.../index.lock': File exists". With it, none fails.
///
/// The rebases are not timed and nothing waits on the reader, so load makes
/// this slower, not flaky: a rebase can only fail here on the lock.
#[test]
fn rebases_beside_a_looping_state_build_never_fail_on_the_index_lock() {
    let repo = TempGitRepo::new();
    repo.write_file("base.txt", "base\n");
    repo.commit("base");
    repo.write_file("main.txt", "main\n");
    repo.commit("main moves");
    repo.run_git(&["checkout", "-b", "feature", "main~1"]);
    repo.write_file("feature.txt", "feature\n");
    repo.commit("feature");
    let untracked = repo.path().join("untracked");
    for dir in 0..20 {
        let dir_path = untracked.join(format!("d{dir}"));
        fs::create_dir_all(&dir_path).unwrap();
        for file in 0..UNTRACKED_FILES / 20 {
            fs::write(dir_path.join(format!("f{file}.txt")), "x\n").unwrap();
        }
    }

    let stop = AtomicBool::new(false);
    let builds = AtomicUsize::new(0);
    let failures = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                local_state(repo.path(), "feature", WorktreeStatusScope::Full);
                builds.fetch_add(1, Ordering::Relaxed);
            }
        });

        // Let the reader get going, so the first rebase is beside it too.
        while builds.load(Ordering::Relaxed) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut failures = Vec::new();
        for round in 0..REBASES {
            // Back and forth between the two bases, so every rebase
            // detaches HEAD and replays the branch's commit.
            let args: &[&str] = if round % 2 == 0 {
                &["rebase", "main"]
            } else {
                &["rebase", "--onto", "main~1", "main"]
            };
            if let Err(stderr) = repo.try_run_git(args) {
                failures.push(format!("rebase {round}: {stderr}"));
                // Leave nothing half done for the next round.
                let _ = repo.try_run_git(&["rebase", "--abort"]);
            }
        }
        stop.store(true, Ordering::Relaxed);
        failures
    });

    assert!(
        failures.is_empty(),
        "{} of {REBASES} rebases failed beside {} state builds:\n{}",
        failures.len(),
        builds.load(Ordering::Relaxed),
        failures.join("\n")
    );
    assert_eq!(
        repo.run_git(&["log", "--format=%s", "-1"]).trim(),
        "feature"
    );
}

/// The refresh writes back what the state builds leave unwritten. After it
/// the index agrees with the files: the `git status` that replaced a stale
/// index in the control above finds nothing to write, and the state builds
/// still write nothing.
#[test]
fn the_refresh_writes_the_index_the_state_builds_leave_stale() {
    let repo = repo_with_stale_index_stat();
    let stale = index_identity(repo.path());
    local_state(repo.path(), "main", WorktreeStatusScope::Full);
    assert_eq!(index_identity(repo.path()), stale);

    refresh_worktree_index(repo.path()).unwrap();

    let refreshed = index_identity(repo.path());
    assert_ne!(refreshed, stale, "the refresh did not write the index");
    assert!(
        !repo.path().join(".git/index.lock").exists(),
        "the refresh left its lock behind"
    );
    repo.run_git(&["status", "--porcelain=1", "--untracked-files=no"]);
    assert_eq!(
        index_identity(repo.path()),
        refreshed,
        "a plain `git status` still had stat information to write after the refresh"
    );
    let state = local_state(repo.path(), "main", WorktreeStatusScope::Full);
    assert!(!state.worktree.dirty, "{:?}", state.worktree);
    assert_eq!(index_identity(repo.path()), refreshed);
}

/// The refresh is a `git status` that takes the lock, which is why it is
/// kept to one caller: while another git command holds `.git/index.lock`
/// it still answers, and it writes nothing.
#[test]
fn the_refresh_writes_nothing_while_the_index_is_locked() {
    let repo = repo_with_stale_index_stat();
    let stale = index_identity(repo.path());
    let lock = repo.path().join(".git/index.lock");
    fs::write(&lock, "").unwrap();

    refresh_worktree_index(repo.path()).unwrap();

    assert_eq!(index_identity(repo.path()), stale);
    assert!(lock.exists(), "the refresh removed another command's lock");
}

/// A checkout writes its files and its index within one second, and git
/// takes a file that is not older than the index for one that may have
/// changed since: it compares the content on every read, and a `git status`
/// that may write the index does, every time. So an index the refresh wrote
/// back in the second the files were written in would settle nothing. The
/// refresh waits for the next second first. Here the tracked file is
/// written as the refresh is called, and the `git status` after it finds
/// nothing left to write.
#[test]
fn a_refresh_in_the_second_its_files_were_written_in_sticks() {
    let repo = TempGitRepo::new();
    repo.write_file("tracked.txt", "tracked\n");
    repo.commit("base");
    fs::File::options()
        .write(true)
        .open(repo.path().join("tracked.txt"))
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();

    refresh_worktree_index(repo.path()).unwrap();

    let refreshed = index_identity(repo.path());
    repo.run_git(&["status", "--porcelain=1", "--untracked-files=no"]);
    assert_eq!(
        index_identity(repo.path()),
        refreshed,
        "the refresh left the index no newer than the file, so git still compares its content"
    );
}

/// Worktree setup waits for the refresh, so the refresh must not wait for a
/// login shell to start in the new worktree, which `cli::run` does there.
/// The test build waits for no shell, so this holds the refresh to the
/// thing that decides it: it runs git with the lite env, and asks for no
/// captured one. The first step is the control, a run that does ask.
#[test]
fn the_refresh_asks_for_no_captured_shell_env() {
    let repo = repo_with_stale_index_stat();
    let stale = index_identity(repo.path());
    let asked = cli::captured_env_asks();
    cli::run(repo.path(), &["rev-parse", "HEAD"]).unwrap();
    assert_eq!(cli::captured_env_asks(), asked + 1);

    refresh_worktree_index(repo.path()).unwrap();

    assert_eq!(
        cli::captured_env_asks(),
        asked + 1,
        "the refresh asked for the captured shell env, which worktree setup would wait for"
    );
    assert_ne!(index_identity(repo.path()), stale);
}
