//! When a side worktree goes: on a real clone with the branch's own
//! worktree, a store that holds the sessions' rows, and side worktrees laid
//! out as Staged lays them out, `…/independent/<session-id>`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod deletes;

use super::*;
use crate::branches::create_independent_worktree;
use crate::store::{CompletionReason, Session, SessionStatus};
use crate::test_utils::{run_git_in, TempDir, TempGitRepo};

/// A clone, the worktree of its branch `feature`, and the rows that make
/// that a local branch of a project.
struct Fixture {
    clone: TempGitRepo,
    root: TempDir,
    main_worktree: PathBuf,
    store: Arc<Store>,
    branch: store::Branch,
    registry: Arc<SessionRegistry>,
}

fn fixture() -> Fixture {
    let clone = TempGitRepo::new();
    clone.write_file("tracked.txt", "base\n");
    clone.commit("base");

    let root = TempDir::new("independent-cleanup");
    let main_worktree = root.path().join("feature");
    clone.run_git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "feature",
        main_worktree.to_str().unwrap(),
    ]);
    run_git_in(
        &main_worktree,
        &["config", "user.email", "test@example.com"],
    );
    run_git_in(&main_worktree, &["config", "user.name", "Test"]);

    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&branch.project_id, main_worktree.to_str().unwrap())
        .with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();

    Fixture {
        clone,
        root,
        main_worktree,
        store,
        branch,
        registry: Arc::new(SessionRegistry::new()),
    }
}

/// How far an independent commit session has got.
#[derive(Clone, Copy)]
enum Stage {
    /// Its agent is implementing.
    Implementing,
    /// Stopped while implementing.
    Stopped,
    /// On the branch's queue, waiting to land.
    Waiting,
    /// Landing its commits.
    Integrating,
    /// Its commits are on the branch, and its run has ended.
    Landed,
}

impl Fixture {
    /// The folder the branch's side worktrees are in.
    fn independent(&self) -> PathBuf {
        self.root.path().join("independent")
    }

    fn side_worktree(&self, session_id: &str) -> PathBuf {
        self.independent().join(session_id)
    }

    /// An independent commit session at `stage`, with its side worktree
    /// and its pending commit.
    fn session(&self, stage: Stage) -> Session {
        // The id names the directory, so the row is made first.
        let mut session = Session::new_running("parallel", Path::new(""))
            .with_agent("conversation-1")
            .as_independent()
            .with_branch(&self.branch.id);
        let side = self.side_worktree(&session.id);
        session.working_dir = side.to_string_lossy().into_owned();
        self.store.create_session(&session).unwrap();
        let commit = store::Commit::new_pending(&self.branch.id).with_session(&session.id);
        self.store.create_commit(&commit).unwrap();

        let created = create_independent_worktree(&self.main_worktree, &side).unwrap();
        assert!(self
            .store
            .set_session_independent_base_sha(&session.id, &created.base_sha)
            .unwrap());

        let id = session.id.as_str();
        let store = &self.store;
        match stage {
            Stage::Implementing => {}
            Stage::Stopped => self.end(id, SessionStatus::Cancelled),
            Stage::Waiting => assert!(store.park_independent_session_for_integration(id).unwrap()),
            Stage::Integrating | Stage::Landed => {
                assert!(store.park_independent_session_for_integration(id).unwrap());
                assert!(store.claim_independent_session_for_integration(id).unwrap());
                if matches!(stage, Stage::Landed) {
                    assert!(store.mark_independent_session_integrated(id).unwrap());
                    self.end(id, SessionStatus::Completed);
                }
            }
        }
        self.store.get_session(id).unwrap().unwrap()
    }

    fn end(&self, session_id: &str, status: SessionStatus) {
        let reason = match status {
            SessionStatus::Completed => CompletionReason::TurnComplete,
            _ => CompletionReason::Interrupted,
        };
        assert!(self
            .store
            .transition_from_running(session_id, status, None, Some(&reason))
            .unwrap());
    }

    /// Pin a snapshot of the branch's worktree for `session_id`, as the
    /// start of its integration turn does, with a change to keep in it.
    fn pin_snapshot(&self, session_id: &str) {
        std::fs::write(self.main_worktree.join("tracked.txt"), "uncommitted\n").unwrap();
        git::snapshot_uncommitted_changes(&self.main_worktree, session_id).unwrap();
        assert!(self.pinned(session_id));
    }

    fn pinned(&self, session_id: &str) -> bool {
        git::pinned_integration_snapshot(&self.main_worktree, session_id)
            .unwrap()
            .is_some()
    }

    /// The worktrees the clone knows, by directory name.
    fn worktrees(&self) -> Vec<String> {
        let listed = self.clone.run_git(&["worktree", "list", "--porcelain"]);
        let mut names: Vec<String> = listed
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .filter_map(|path| Path::new(path).file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// What [`Self::worktrees`] lists when no side worktree is left: the
    /// clone's own checkout and the branch's worktree.
    fn clone_and_branch_worktree(&self) -> Vec<String> {
        let clone = std::fs::canonicalize(self.clone.path()).unwrap();
        let mut names = vec![
            "feature".to_string(),
            clone.file_name().unwrap().to_string_lossy().into_owned(),
        ];
        names.sort();
        names
    }

    /// The clones of the fixture's project, as the launch sweep is given
    /// them.
    fn clones(&self) -> Vec<PathBuf> {
        vec![self.clone.path().to_path_buf()]
    }

    fn knows(&self, session_id: &str) -> bool {
        self.worktrees().iter().any(|name| name == session_id)
    }
}

/// The session the run of [`Fixture::session`] works in, with the
/// repository subpath a session's working directory can carry.
fn working_dir(session: &Session) -> PathBuf {
    Path::new(&session.working_dir).join("apps").join("staged")
}

// ---------------------------------------------------------------------------
// The rule
// ---------------------------------------------------------------------------

/// A side worktree lasts as long as its session's row, until the session's
/// commits are on the branch.
#[test]
fn a_row_keeps_its_side_worktree_until_its_commits_have_landed() {
    let f = fixture();
    assert!(!keeps_side_worktree(None), "a row that is gone");
    for (stage, kept) in [
        (Stage::Implementing, true),
        (Stage::Stopped, true),
        (Stage::Waiting, true),
        (Stage::Integrating, true),
        (Stage::Landed, false),
    ] {
        let session = f.session(stage);
        assert_eq!(
            keeps_side_worktree(Some(&session)),
            kept,
            "{:?} {:?}",
            session.status,
            session.independent_phase
        );
    }
}

// ---------------------------------------------------------------------------
// At the end of a run
// ---------------------------------------------------------------------------

/// The run that lands a session's commits is the last thing to use its
/// side worktree. It goes then, from the disk and from the clone, and the
/// branch's own worktree is not touched.
#[test]
fn a_session_that_has_landed_gives_up_its_side_worktree_at_the_end_of_its_run() {
    let f = fixture();
    let session = f.session(Stage::Landed);
    let side = f.side_worktree(&session.id);
    assert!(side.is_dir() && f.knows(&session.id));

    let outcome = remove_side_worktree_after_run(&f.store, &working_dir(&session), &session.id);

    assert_eq!(outcome, SideWorktree::Removed);
    assert!(!side.exists());
    assert!(!f.knows(&session.id), "{:?}", f.worktrees());
    assert_eq!(f.worktrees(), f.clone_and_branch_worktree());
    assert!(f.main_worktree.join("tracked.txt").is_file());
    // The row is the session's history, and stays.
    assert!(f.store.get_session(&session.id).unwrap().is_some());
    // Nothing is left to do a second time.
    assert_eq!(
        remove_side_worktree_after_run(&f.store, &working_dir(&session), &session.id),
        SideWorktree::Absent
    );
}

/// A run that ends any other way leaves the worktree for Continue or
/// Retry: stopped while implementing, parked to wait for the branch, or
/// stopped while landing.
#[test]
fn a_session_that_has_not_landed_keeps_its_side_worktree_at_the_end_of_its_run() {
    let f = fixture();
    for stage in [Stage::Stopped, Stage::Waiting, Stage::Integrating] {
        let session = f.session(stage);
        if matches!(stage, Stage::Integrating) {
            f.end(&session.id, SessionStatus::Cancelled);
        }

        let outcome = remove_side_worktree_after_run(&f.store, &working_dir(&session), &session.id);

        assert_eq!(outcome, SideWorktree::Kept);
        assert!(f.side_worktree(&session.id).is_dir());
        assert!(f.knows(&session.id));
    }
}

/// A row deleted while its agent ran is gone by the time the run ends, and
/// the run's end is what removes the worktree the delete left to it.
#[test]
fn a_run_whose_row_was_deleted_removes_its_side_worktree_when_it_ends() {
    let f = fixture();
    let session = f.session(Stage::Implementing);
    f.store.delete_session(&session.id).unwrap();

    let outcome = remove_side_worktree_after_run(&f.store, &working_dir(&session), &session.id);

    assert_eq!(outcome, SideWorktree::Removed);
    assert!(!f.side_worktree(&session.id).exists());
    assert!(!f.knows(&session.id));
}

/// Every session's run ends through the same call. A serial session's
/// working directory is the branch's worktree, and that is never one to
/// remove, whatever became of the row.
#[test]
fn the_end_of_a_serial_sessions_run_removes_nothing() {
    let f = fixture();
    let session = Session::new_running("serial", &f.main_worktree).with_branch(&f.branch.id);
    f.store.create_session(&session).unwrap();
    f.store.delete_session(&session.id).unwrap();

    let outcome = remove_side_worktree_after_run(&f.store, &f.main_worktree, &session.id);

    assert_eq!(outcome, SideWorktree::Absent);
    assert!(f.main_worktree.join("tracked.txt").is_file());
    assert_eq!(f.worktrees(), f.clone_and_branch_worktree());
}

// ---------------------------------------------------------------------------
// When a session or its pending commit is deleted
// ---------------------------------------------------------------------------

/// Deleting a session that nothing is running removes its side worktree
/// and the snapshot refs an unfinished integration left in the clone.
#[test]
fn deleting_a_session_removes_its_side_worktree_and_its_snapshot() {
    let f = fixture();
    let session = f.session(Stage::Integrating);
    f.pin_snapshot(&session.id);
    f.end(&session.id, SessionStatus::Cancelled);
    let session = f.store.get_session(&session.id).unwrap().unwrap();
    f.store.delete_session(&session.id).unwrap();

    let cleanup = release_deleted_session(&f.store, &f.registry, session.clone());
    cleanup.expect("a cleanup thread").join().unwrap();

    assert!(!f.side_worktree(&session.id).exists());
    assert!(!f.knows(&session.id));
    assert!(!f.pinned(&session.id));
    // The branch's worktree is as the user left it.
    assert_eq!(
        std::fs::read_to_string(f.main_worktree.join("tracked.txt")).unwrap(),
        "uncommitted\n"
    );
    // Here it was. Where a restore reset the worktree and stopped short of
    // putting the changes back, the snapshot's commit is the only place
    // they are, so it stays reachable under a ref the sweep leaves alone.
    let kept = git::list_kept_changes(&f.main_worktree, &session.id).unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(
        run_git_in(
            &f.main_worktree,
            &["show", &format!("{}:tracked.txt", kept[0])]
        ),
        "uncommitted"
    );
    sweep_snapshots_in(&f.store, &f.main_worktree);
    assert_eq!(
        git::list_kept_changes(&f.main_worktree, &session.id).unwrap(),
        kept
    );
}

/// The command a client deletes a session with does the same, after it
/// has deleted the row.
#[test]
fn the_delete_session_command_removes_the_side_worktree() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let app = tauri::test::mock_app();

    crate::session_commands::delete_session_impl(&f.registry, &f.store, app.handle(), &session.id)
        .unwrap();

    assert!(f.store.get_session(&session.id).unwrap().is_none());
    wait_until_gone(&f.side_worktree(&session.id));
    assert!(!f.knows(&session.id));
}

/// Deleting the pending commit of a session takes the session's row with
/// it, and the worktree that held what the commit was to become.
#[test]
fn deleting_a_pending_commit_removes_its_sessions_side_worktree() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let commit = f.store.get_commit_by_session(&session.id).unwrap().unwrap();
    let app = tauri::test::mock_app();

    crate::timeline::delete_pending_commit_impl(
        &f.store,
        &f.registry,
        app.handle(),
        &commit.id,
        true,
    )
    .unwrap();

    assert!(f.store.get_commit(&commit.id).unwrap().is_none());
    assert!(f.store.get_session(&session.id).unwrap().is_none());
    wait_until_gone(&f.side_worktree(&session.id));
    assert!(!f.knows(&session.id));
}

/// A session whose row went while a run of it is live still has an agent
/// in its worktree, and if that run is landing (one of another Staged
/// process, which a delete here does not wait for), a snapshot the run
/// needs to put the branch's worktree back. Both are left to the end of
/// that run, which finds the row gone.
#[test]
fn a_session_deleted_while_it_runs_is_left_to_the_end_of_its_run() {
    let f = fixture();
    let session = f.session(Stage::Integrating);
    f.pin_snapshot(&session.id);
    let running = f.registry.hold(&session.id);
    f.store.delete_session(&session.id).unwrap();

    assert!(release_deleted_session(&f.store, &f.registry, session.clone()).is_none());
    assert!(f.side_worktree(&session.id).is_dir());
    assert!(f.pinned(&session.id), "the run restores from it");

    drop(running);
    assert_eq!(
        remove_side_worktree_after_run(&f.store, &working_dir(&session), &session.id),
        SideWorktree::Removed
    );
}

// ---------------------------------------------------------------------------
// When the session is landing its commits
// ---------------------------------------------------------------------------

/// The run of a session that is landing: registered, as the runner's is,
/// and stopped in a cherry-pick in the branch's worktree. Once a Stop
/// reaches it, it puts the worktree back and ends its row, as the runner
/// does, and only then goes. What it saw of its row and of the branch
/// just before it went is returned.
struct LandingRun {
    thread: std::thread::JoinHandle<Seen>,
}

/// What a [`LandingRun`] found after it was stopped and had settled.
struct Seen {
    /// The session's row was still there.
    row: bool,
    /// The session's pending commit was still there.
    commit: bool,
    /// The branch's worktree still counted as in use.
    branch_worktree_in_use: bool,
}

impl Fixture {
    /// A session landing its commits, part way through a turn that has
    /// left a file of its own in the branch's worktree.
    fn landing(&self) -> (Session, LandingRun) {
        let session = self.session(Stage::Integrating);
        self.pin_snapshot(&session.id);
        std::fs::write(self.main_worktree.join("tracked.txt"), "the turn's\n").unwrap();
        std::fs::write(self.main_worktree.join("turn-output.log"), "log\n").unwrap();

        let registration = self.registry.register_external(&session.id);
        let store = Arc::clone(&self.store);
        let main_worktree = self.main_worktree.clone();
        let branch_id = self.branch.id.clone();
        let id = session.id.clone();
        let thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !registration.token().is_cancelled() {
                assert!(Instant::now() < deadline, "nothing stopped the run");
                std::thread::sleep(Duration::from_millis(10));
            }
            // Settling takes a moment: the agent is stopped, then git.
            std::thread::sleep(Duration::from_millis(300));
            git::restore_worktree_to_snapshot(
                &main_worktree,
                "feature",
                &id,
                git::SinceSnapshot::Held,
            )
            .unwrap();
            let seen = Seen {
                row: store.get_session(&id).unwrap().is_some(),
                commit: store.get_commit_by_session(&id).unwrap().is_some(),
                branch_worktree_in_use: store
                    .has_running_session_in_branch_worktree(&branch_id)
                    .unwrap(),
            };
            let _ = store.transition_from_running(
                &id,
                SessionStatus::Cancelled,
                None,
                Some(&CompletionReason::Interrupted),
            );
            drop(registration);
            seen
        });
        (session, LandingRun { thread })
    }

    /// The branch's worktree is as it was before the landing's turn.
    fn assert_branch_worktree_put_back(&self) {
        assert_eq!(
            std::fs::read_to_string(self.main_worktree.join("tracked.txt")).unwrap(),
            "uncommitted\n"
        );
        assert!(!self.main_worktree.join("turn-output.log").exists());
    }
}

/// A `running` row in the integrating phase is what keeps the branch's
/// next session out of the branch's worktree. Deleting it while its run
/// is in the middle of the landing would hand the worktree on before the
/// run has put it back. The delete stops the run and waits: until the run
/// has settled the row is still there, holding the branch, and it goes
/// only after.
#[test]
fn deleting_a_session_that_is_landing_waits_for_its_run_to_put_the_worktree_back() {
    let f = fixture();
    let (session, run) = f.landing();
    let app = tauri::test::mock_app();

    crate::session_commands::delete_session_impl(&f.registry, &f.store, app.handle(), &session.id)
        .unwrap();

    // The delete returned after the run was done.
    assert!(run.thread.is_finished());
    let seen = run.thread.join().unwrap();
    assert!(seen.row, "the row outlived the landing's run");
    assert!(
        seen.branch_worktree_in_use,
        "the branch stayed taken until the run had settled"
    );
    f.assert_branch_worktree_put_back();
    assert!(f.store.get_session(&session.id).unwrap().is_none());
    assert!(!f.pinned(&session.id));
    wait_until_gone(&f.side_worktree(&session.id));
}

/// The same for the pending commit's delete, which takes the session's
/// row with it: nothing is deleted until the landing's run has settled.
#[test]
fn deleting_the_pending_commit_of_a_landing_session_waits_for_its_run() {
    let f = fixture();
    let (session, run) = f.landing();
    let commit = f.store.get_commit_by_session(&session.id).unwrap().unwrap();
    let app = tauri::test::mock_app();

    crate::timeline::delete_pending_commit_impl(
        &f.store,
        &f.registry,
        app.handle(),
        &commit.id,
        true,
    )
    .unwrap();

    assert!(run.thread.is_finished());
    let seen = run.thread.join().unwrap();
    assert!(seen.row && seen.commit, "nothing went under the run");
    assert!(seen.branch_worktree_in_use);
    f.assert_branch_worktree_put_back();
    assert!(f.store.get_commit(&commit.id).unwrap().is_none());
    assert!(f.store.get_session(&session.id).unwrap().is_none());
    wait_until_gone(&f.side_worktree(&session.id));
}

/// A run that does not settle in time keeps its row: the delete is
/// refused with nothing deleted, and the branch stays taken.
#[test]
fn a_landing_that_does_not_settle_in_time_is_not_deleted() {
    let f = fixture();
    let session = f.session(Stage::Integrating);
    f.pin_snapshot(&session.id);
    let run = f.registry.register_external(&session.id);
    let mut deleted = false;

    let refused = deleting::delete_once_integration_has_settled_within(
        &f.store,
        &f.registry,
        &session.id,
        Duration::from_millis(200),
        || {
            deleted = true;
            Ok(())
        },
    )
    .unwrap_err();

    assert!(refused.contains("was not deleted"), "{refused}");
    assert!(!deleted);
    assert!(run.token().is_cancelled(), "the run was told to stop");
    assert!(f.store.get_session(&session.id).unwrap().is_some());
    assert!(f
        .store
        .has_running_session_in_branch_worktree(&f.branch.id)
        .unwrap());
    assert!(f.pinned(&session.id));
}

/// Only a landing is waited for. A session that is implementing is in its
/// own worktree, and its row goes at once, as it always did.
#[test]
fn deleting_a_session_that_is_implementing_does_not_wait_for_its_run() {
    let f = fixture();
    let session = f.session(Stage::Implementing);
    let run = f.registry.register_external(&session.id);
    let app = tauri::test::mock_app();

    crate::session_commands::delete_session_impl(&f.registry, &f.store, app.handle(), &session.id)
        .unwrap();

    assert!(f.store.get_session(&session.id).unwrap().is_none());
    assert!(run.token().is_cancelled());
    // Its worktree is the run's until the run ends.
    assert!(f.side_worktree(&session.id).is_dir());
}

/// A Stop that reaches a landing between its claim and its run's
/// registration is kept for the registration, so the wait is not on a run
/// that never hears of it.
#[test]
fn a_landing_that_has_yet_to_register_is_stopped_when_it_does() {
    let f = fixture();
    let session = f.session(Stage::Integrating);
    let starting = f.registry.hold(&session.id);

    let refused = deleting::delete_once_integration_has_settled_within(
        &f.store,
        &f.registry,
        &session.id,
        Duration::from_millis(100),
        || Ok(()),
    );
    assert!(refused.is_err());

    let run = f.registry.register_external(&session.id);
    drop(starting);
    assert!(run.token().is_cancelled());
}

/// A serial session holds nothing outside its row.
#[test]
fn deleting_a_serial_session_starts_no_cleanup() {
    let f = fixture();
    let session = Session::new_running("serial", &f.main_worktree).with_branch(&f.branch.id);
    f.store.create_session(&session).unwrap();
    f.store.delete_session(&session.id).unwrap();

    assert!(release_deleted_session(&f.store, &f.registry, session).is_none());
    assert!(f.main_worktree.is_dir());
}

// ---------------------------------------------------------------------------
// On branch teardown
// ---------------------------------------------------------------------------

/// Tearing a branch down removes the side worktree and the snapshot of
/// every session of the branch that has yet to land, whatever its status,
/// before the branch's own worktree goes.
#[test]
fn tearing_a_branch_down_removes_its_sessions_side_worktrees_and_snapshots() {
    let f = fixture();
    let stopped = f.session(Stage::Stopped);
    let waiting = f.session(Stage::Waiting);
    let integrating = f.session(Stage::Integrating);
    f.pin_snapshot(&integrating.id);
    f.end(&integrating.id, SessionStatus::Error);

    release_branch_sessions_at(&f.store, &f.branch, f.clone.path(), |session_id| {
        Some(f.side_worktree(session_id))
    });

    for session in [&stopped, &waiting, &integrating] {
        assert!(!f.side_worktree(&session.id).exists());
    }
    assert!(!f.pinned(&integrating.id));
    assert_eq!(f.worktrees(), f.clone_and_branch_worktree());
    // Only what the sessions held: the teardown removes the branch's own
    // worktree itself.
    assert!(f.main_worktree.is_dir());
}

/// Another branch's sessions are not this teardown's.
#[test]
fn tearing_a_branch_down_leaves_other_branches_sessions_alone() {
    let f = fixture();
    let ours = f.session(Stage::Stopped);
    let other = store::Branch::new(&f.branch.project_id, "other", "main");
    f.store.create_branch(&other).unwrap();

    release_branch_sessions_at(&f.store, &other, f.clone.path(), |session_id| {
        Some(f.side_worktree(session_id))
    });

    assert!(f.side_worktree(&ours.id).is_dir());
    assert!(f.knows(&ours.id));
}

/// The teardown lets go of the sessions' worktrees while their rows can
/// still be read and the clone still has the branch's worktree: before it
/// removes that worktree, and before the caller deletes the rows.
#[test]
fn branch_teardown_releases_side_worktrees_before_the_branch_worktree() {
    let source = include_str!("../../branches.rs");
    let body = &source[source
        .find("\npub(crate) fn cleanup_branch_resources(")
        .expect("cleanup_branch_resources")..];
    let body = &body[..body.find("\n}\n").expect("end of function")];
    let release = body
        .find("independent_cleanup::release_branch_sessions(store, branch, &repo_path);")
        .expect("the release");
    let remove = body
        .find("git::remove_worktree(&repo_path, worktree_path)")
        .expect("the branch worktree's removal");
    assert!(release < remove);
}

// ---------------------------------------------------------------------------
// The launch sweep
// ---------------------------------------------------------------------------

/// The sweep reads the folder and the rows. A directory whose session is
/// still there and has not landed stays, running or not. One whose session
/// has landed, or whose row is gone, goes, whether or not git still knows
/// it as a worktree.
#[test]
fn the_sweep_keeps_live_sessions_worktrees_and_removes_the_rest() {
    let f = fixture();
    let implementing = f.session(Stage::Implementing);
    let stopped = f.session(Stage::Stopped);
    let waiting = f.session(Stage::Waiting);
    let integrating = f.session(Stage::Integrating);
    // Left behind: a session that landed and whose removal did not happen,
    // one whose row was deleted while its agent ran, and a directory an
    // interrupted add left that git never knew.
    let landed = f.session(Stage::Landed);
    let deleted = f.session(Stage::Stopped);
    f.store.delete_session(&deleted.id).unwrap();
    let forgotten = "0f0e0d0c-half-made";
    std::fs::create_dir_all(f.side_worktree(forgotten).join("src")).unwrap();
    // Not a side worktree: the name could not be a session id.
    std::fs::write(f.independent().join("notes.txt"), "mine\n").unwrap();

    let outcome = sweep_side_worktrees_in(&f.store, &f.independent(), &f.clones());

    let sorted = |mut ids: Vec<String>| {
        ids.sort();
        ids
    };
    assert_eq!(
        outcome.kept,
        sorted(vec![
            implementing.id.clone(),
            stopped.id.clone(),
            waiting.id.clone(),
            integrating.id.clone(),
        ])
    );
    assert_eq!(
        outcome.removed,
        sorted(vec![
            landed.id.clone(),
            deleted.id.clone(),
            forgotten.to_string()
        ])
    );
    assert!(outcome.left.is_empty());

    for kept in [&implementing, &stopped, &waiting, &integrating] {
        assert!(f.side_worktree(&kept.id).join("tracked.txt").is_file());
        assert!(f.knows(&kept.id));
    }
    for removed in [landed.id.as_str(), deleted.id.as_str(), forgotten] {
        assert!(!f.side_worktree(removed).exists());
        assert!(!f.knows(removed));
    }
    assert!(f.independent().join("notes.txt").is_file());
    assert!(f.main_worktree.is_dir());

    // A second sweep finds nothing to do.
    let again = sweep_side_worktrees_in(&f.store, &f.independent(), &f.clones());
    assert!(again.removed.is_empty() && again.left.is_empty());
    assert_eq!(again.kept, outcome.kept);
}

/// A snapshot is restored only for a session that has yet to land. One
/// still in the clone for a session that landed is from before its
/// landing, and one for a session whose row is gone has nobody to restore
/// it. The launch sweep drops both, and keeps those of the sessions an
/// unfinished integration may still need.
#[test]
fn the_sweep_drops_the_snapshots_of_landed_and_deleted_sessions() {
    let f = fixture();
    let integrating = f.session(Stage::Integrating);
    f.pin_snapshot(&integrating.id);
    let stopped = f.session(Stage::Integrating);
    pin_bare_snapshot(&f, &stopped.id);
    f.end(&stopped.id, SessionStatus::Cancelled);
    let landed = f.session(Stage::Landed);
    pin_bare_snapshot(&f, &landed.id);
    let deleted = f.session(Stage::Stopped);
    pin_bare_snapshot(&f, &deleted.id);
    f.store.delete_session(&deleted.id).unwrap();

    let mut dropped = sweep_snapshots_in(&f.store, f.clone.path());

    dropped.sort();
    let mut expected = vec![landed.id.clone(), deleted.id.clone()];
    expected.sort();
    assert_eq!(dropped, expected);
    assert!(f.pinned(&integrating.id));
    assert!(f.pinned(&stopped.id));
    assert!(!f.pinned(&landed.id));
    assert!(!f.pinned(&deleted.id));
    assert!(sweep_snapshots_in(&f.store, f.clone.path()).is_empty());
}

/// Pin a snapshot for `session_id` at the branch's tip, as an integration
/// of it would have.
fn pin_bare_snapshot(f: &Fixture, session_id: &str) {
    git::snapshot_uncommitted_changes(&f.main_worktree, session_id).unwrap();
    assert!(f.pinned(session_id));
}

// ---------------------------------------------------------------------------
// The lifetime of kept commits and landing marks
// ---------------------------------------------------------------------------

const DAY: u64 = 24 * 60 * 60;
/// When the kept commits of these tests were kept, in seconds.
const KEPT_AT: u64 = 1_800_000_000;

fn days_after_keeping(days: u64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + Duration::from_secs(KEPT_AT + days * DAY)
}

impl Fixture {
    /// Keep a commit for `session_id`, as a restore that set work aside
    /// does, at [`KEPT_AT`].
    fn keep_a_commit(&self, session_id: &str) -> git::KeptChanges {
        std::fs::write(
            self.main_worktree.join("tracked.txt"),
            format!("work set aside for {session_id}\n"),
        )
        .unwrap();
        let commit = run_git_in(&self.main_worktree, &["stash", "create"]);
        run_git_in(&self.main_worktree, &["checkout", "--", "tracked.txt"]);
        git::keep_changes_at(&self.main_worktree, session_id, &commit, KEPT_AT).unwrap()
    }

    fn kept_refs(&self) -> Vec<String> {
        git::list_kept_refs(self.clone.path())
            .unwrap()
            .into_iter()
            .map(|kept| kept.reference)
            .collect()
    }

    fn sweep_kept(&self, days: u64) -> Vec<String> {
        sweep_kept_refs_in(&self.store, self.clone.path(), days_after_keeping(days))
    }
}

/// A kept commit is work Staged took out of a worktree, and a session
/// that has yet to land may still be pointing its user at it: the row's
/// text names the commit, and a Retry replaces that text without the
/// work having been looked at. However old, it stays while the row does.
#[test]
fn a_kept_commit_stays_for_as_long_as_its_session_has_yet_to_land() {
    let f = fixture();
    let stopped = f.session(Stage::Stopped);
    let waiting = f.session(Stage::Waiting);
    let integrating = f.session(Stage::Integrating);
    for session in [&stopped, &waiting, &integrating] {
        f.keep_a_commit(&session.id);
    }
    let kept = f.kept_refs();
    assert_eq!(kept.len(), 3);

    assert_eq!(f.sweep_kept(10 * 365), [""; 0]);

    assert_eq!(f.kept_refs(), kept);
}

/// Deleting the session does not take its kept commits: the delete is
/// itself something that keeps one, and the row's text, which said where
/// the others are, goes with the row. They stay for the lifetime and go
/// after it. (These were kept at a time that has not come yet, so the
/// delete has no earlier time to start their count again from: see
/// `a_deleted_sessions_kept_commits_have_their_time_from_the_delete`.)
#[test]
fn a_deleted_sessions_kept_commit_goes_after_its_lifetime_and_not_before() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let kept = f.keep_a_commit(&session.id);
    f.store.delete_session(&session.id).unwrap();
    let cleanup = release_deleted_session(&f.store, &f.registry, session.clone());
    cleanup.expect("a cleanup thread").join().unwrap();
    assert_eq!(
        f.kept_refs(),
        [kept.reference.clone()],
        "the delete left it"
    );

    assert_eq!(f.sweep_kept(0), [""; 0]);
    assert_eq!(f.sweep_kept(29), [""; 0]);
    assert_eq!(f.kept_refs(), [kept.reference.clone()]);
    // Still a commit a prune leaves alone.
    f.clone.run_git(&["gc", "-q", "--prune=now"]);
    f.clone.run_git(&["cat-file", "-e", &kept.commit]);

    assert_eq!(f.sweep_kept(30), [kept.reference]);

    assert_eq!(f.kept_refs(), [""; 0]);
    assert_eq!(f.sweep_kept(31), [""; 0]);
}

/// A session that has landed goes the same way, unless its row's text
/// still names the commit: then someone is still being pointed at it.
#[test]
fn a_landed_sessions_kept_commit_goes_after_its_lifetime_unless_its_row_names_it() {
    let f = fixture();
    let landed = f.session(Stage::Landed);
    let forgotten = f.keep_a_commit(&landed.id);
    // Landed, with a row that says where something of its went.
    let named = f.session(Stage::Integrating);
    let pointed_at = f.keep_a_commit(&named.id);
    assert!(f
        .store
        .mark_independent_session_integrated(&named.id)
        .unwrap());
    let text = format!(
        "kept in the commit {}: `git stash apply {}`",
        pointed_at.commit, pointed_at.commit
    );
    assert!(f
        .store
        .transition_from_running(
            &named.id,
            SessionStatus::Error,
            Some(&text),
            Some(&CompletionReason::TurnComplete),
        )
        .unwrap());
    assert_eq!(
        f.store
            .get_session(&named.id)
            .unwrap()
            .unwrap()
            .error_message
            .as_deref(),
        Some(text.as_str())
    );

    assert_eq!(f.sweep_kept(29), [""; 0]);
    assert_eq!(f.sweep_kept(400), [forgotten.reference]);

    assert_eq!(f.kept_refs(), [pointed_at.reference.clone()]);

    // The row goes, and the commit after it.
    f.store.delete_session(&named.id).unwrap();
    assert_eq!(f.sweep_kept(400), [pointed_at.reference]);
}

/// When a commit of these tests was kept "long ago": years before now.
const LONG_AGO: u64 = 1_500_000_000;

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

impl Fixture {
    /// [`Self::keep_a_commit`], kept at [`LONG_AGO`].
    fn keep_a_commit_long_ago(&self, session_id: &str) -> git::KeptChanges {
        let kept = self.keep_a_commit(session_id);
        run_git_in(
            &self.main_worktree,
            &["update-ref", "-d", &kept.reference, &kept.commit],
        );
        git::keep_changes_at(&self.main_worktree, session_id, &kept.commit, LONG_AGO).unwrap()
    }

    /// The kept refs of the clone, as the sweep reads them.
    fn kept(&self) -> Vec<git::KeptRef> {
        git::list_kept_refs(self.clone.path()).unwrap()
    }

    /// The sweep, `days` after now.
    fn sweep_kept_from_now(&self, days: u64) -> Vec<String> {
        let at = std::time::SystemTime::now() + Duration::from_secs(days * DAY);
        sweep_kept_refs_in(&self.store, self.clone.path(), at)
    }
}

/// A session that sat failed for years kept its commit all that time: the
/// row pointed at it. Deleted, nothing points at it, and the commit has
/// its lifetime from the delete. Counted from when it was kept, the first
/// launch after the delete would take it, with the row that said where it
/// was already gone.
#[test]
fn a_deleted_sessions_kept_commits_have_their_time_from_the_delete() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let kept = f.keep_a_commit_long_ago(&session.id);
    assert_eq!(f.sweep_kept_from_now(0), [""; 0], "the row keeps it");
    let before = now_seconds();
    f.store.delete_session(&session.id).unwrap();
    let cleanup = release_deleted_session(&f.store, &f.registry, session.clone());
    cleanup.expect("a cleanup thread").join().unwrap();

    let refs = f.kept();
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert_eq!(refs[0].commit, kept.commit);
    assert!(
        refs[0].kept_at.is_some_and(|at| at >= before),
        "its time still runs from {LONG_AGO}: {refs:?}"
    );
    assert_eq!(f.sweep_kept_from_now(0), [""; 0]);
    assert_eq!(f.sweep_kept_from_now(29), [""; 0]);
    f.clone.run_git(&["gc", "-q", "--prune=now"]);
    f.clone.run_git(&["cat-file", "-e", &kept.commit]);

    assert_eq!(f.sweep_kept_from_now(31), [refs[0].reference.clone()]);
    assert_eq!(f.kept_refs(), [""; 0]);
}

/// The same for a row that was deleted while its agent ran: the delete
/// left the worktree, and what the session had kept, to the end of the
/// run.
#[test]
fn a_session_deleted_under_its_run_has_its_kept_commits_time_from_the_runs_end() {
    let f = fixture();
    let session = f.session(Stage::Implementing);
    let kept = f.keep_a_commit_long_ago(&session.id);
    let before = now_seconds();
    f.store.delete_session(&session.id).unwrap();

    let outcome = remove_side_worktree_after_run(&f.store, &working_dir(&session), &session.id);

    assert_eq!(outcome, SideWorktree::Removed);
    let refs = f.kept();
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert_eq!(refs[0].commit, kept.commit);
    assert!(refs[0].kept_at.is_some_and(|at| at >= before), "{refs:?}");
    assert_eq!(f.sweep_kept_from_now(0), [""; 0]);
}

/// A run that ends with its row still there starts no count: the row
/// keeps the refs, and their names stay as they were.
#[test]
fn a_run_that_ends_with_its_row_leaves_its_kept_commits_time_alone() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let kept = f.keep_a_commit_long_ago(&session.id);

    let outcome = remove_side_worktree_after_run(&f.store, &working_dir(&session), &session.id);

    assert_eq!(outcome, SideWorktree::Kept);
    assert_eq!(f.kept_refs(), [kept.reference]);
}

/// Counting again renames the ref and nothing else: the commit is the
/// same, there is one ref for it, a ref that says no time is left alone,
/// and a time is never moved back.
#[test]
fn counting_a_kept_commits_time_again_renames_its_ref_and_nothing_else() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let other = f.session(Stage::Stopped);
    let kept = f.keep_a_commit_long_ago(&session.id);
    let others = f.keep_a_commit_long_ago(&other.id);
    let namespace = git::kept_changes_namespace(&session.id).unwrap();
    let undated = format!("{namespace}{}", kept.commit);
    f.clone.run_git(&["update-ref", &undated, &kept.commit]);

    let renamed =
        git::restamp_kept_refs_at(&f.main_worktree, &session.id, LONG_AGO + 5 * DAY).unwrap();

    assert_eq!(renamed, 1);
    let restamped = format!("{namespace}{}-{}", LONG_AGO + 5 * DAY, kept.commit);
    let mut expected = vec![others.reference.clone(), undated.clone(), restamped.clone()];
    expected.sort();
    assert_eq!(f.kept_refs(), expected, "another session's are not touched");
    f.clone.run_git(&["cat-file", "-e", &kept.commit]);

    // Not moved back, and not renamed to the name it has.
    for at in [LONG_AGO, LONG_AGO + 5 * DAY] {
        assert_eq!(
            git::restamp_kept_refs_at(&f.main_worktree, &session.id, at).unwrap(),
            0
        );
    }
    assert_eq!(f.kept_refs(), expected);
}

/// A ref whose name says nothing of when it was kept is never taken for
/// an old one.
#[test]
fn a_kept_ref_that_does_not_say_when_it_was_kept_is_left_alone() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let kept = f.keep_a_commit(&session.id);
    let undated = format!(
        "{}{}",
        git::kept_changes_namespace(&session.id).unwrap(),
        kept.commit
    );
    f.clone.run_git(&["update-ref", &undated, &kept.commit]);
    f.store.delete_session(&session.id).unwrap();

    assert_eq!(f.sweep_kept(10 * 365), [kept.reference]);

    assert_eq!(f.kept_refs(), [undated]);
}

/// Keeping a commit the session has kept already keeps the ref it has,
/// and the time: a restore tried again does not make the work younger,
/// and does not leave a second ref to go later.
#[test]
fn keeping_a_commit_again_keeps_its_ref_and_its_time() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let kept = f.keep_a_commit(&session.id);

    let again = git::keep_changes(&f.main_worktree, &session.id, &kept.commit).unwrap();

    assert_eq!(again, kept);
    assert_eq!(f.kept_refs(), [kept.reference]);
}

/// The mark of a landing whose record was cut short is read by the
/// session's next attempt, so it stays while the session has yet to land.
/// For a session that landed since, or one that is gone, nothing will
/// ask: the launch sweep and the session's own release drop it.
#[test]
fn landing_marks_go_with_sessions_that_landed_or_are_gone() {
    let f = fixture();
    let head = run_git_in(&f.main_worktree, &["rev-parse", "HEAD"]);
    let mark = |session: &Session| {
        git::mark_landing(&f.main_worktree, &session.id, &head, &head).unwrap();
    };
    let integrating = f.session(Stage::Integrating);
    let landed = f.session(Stage::Landed);
    let deleted = f.session(Stage::Stopped);
    let released = f.session(Stage::Stopped);
    for session in [&integrating, &landed, &deleted, &released] {
        mark(session);
    }
    f.store.delete_session(&deleted.id).unwrap();

    // The session's own release, as a delete or a branch teardown runs it.
    release_session(&released.id, Some(&f.main_worktree), None, None);
    let mut expected = vec![
        integrating.id.clone(),
        landed.id.clone(),
        deleted.id.clone(),
    ];
    expected.sort();
    assert_eq!(git::list_landing_marks(f.clone.path()).unwrap(), expected);

    sweep_snapshots_in(&f.store, f.clone.path());

    assert_eq!(
        git::list_landing_marks(f.clone.path()).unwrap(),
        [integrating.id.clone()]
    );
    assert_eq!(
        git::marked_landing(&f.main_worktree, &integrating.id, &head).unwrap(),
        Some(head)
    );
}

/// The launch sweep is where the kept refs are looked at, for each of a
/// project's clones.
#[test]
fn the_launch_sweep_lets_go_of_old_kept_commits() {
    let source = include_str!("../independent_cleanup.rs");
    let sweep = source
        .split("pub(crate) fn sweep_orphaned_side_worktrees")
        .nth(1)
        .expect("the launch sweep");
    let sweep = &sweep[..sweep.find("\n}\n").expect("end of function")];
    assert!(sweep.contains("sweep_kept_refs_in(store, clone, SystemTime::now())"));
}

/// The launch sweep is where that runs, for each of a project's clones.
#[test]
fn the_launch_sweep_drops_snapshots_before_it_removes_worktrees() {
    let source = include_str!("../independent_cleanup.rs");
    let sweep = source
        .split("pub(crate) fn sweep_orphaned_side_worktrees")
        .nth(1)
        .expect("the launch sweep");
    let snapshots = sweep
        .find("sweep_snapshots_in(store, clone)")
        .expect("the snapshot sweep");
    let worktrees = sweep
        .find("sweep_side_worktrees_in(store, &root, &clones)")
        .expect("the worktree sweep");
    assert!(snapshots < worktrees);
}

/// A `git worktree add` that was killed part way leaves a directory that
/// does not name its clone, and an entry in the clone that git keeps
/// locked, which a prune steps over. The sweep is given the project's
/// clones, and clears both.
#[test]
fn the_sweep_clears_what_a_killed_add_left_in_the_clone() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    let side = f.side_worktree(&session.id);
    f.clone.run_git(&[
        "worktree",
        "lock",
        "--reason",
        "initializing",
        side.to_str().unwrap(),
    ]);
    std::fs::remove_file(side.join(".git")).unwrap();
    f.store.delete_session(&session.id).unwrap();
    assert_eq!(git::clone_of_side_worktree(&side), None);

    let outcome = sweep_side_worktrees_in(&f.store, &f.independent(), &f.clones());

    assert_eq!(outcome.removed, std::slice::from_ref(&session.id));
    assert!(!side.exists());
    assert!(!f.knows(&session.id), "{:?}", f.worktrees());
    assert!(f.main_worktree.join("tracked.txt").is_file());
}

/// The rule is asked again once the clone's lock is held. A session that
/// was started over in between has its row back in a phase that keeps the
/// worktree, and keeps it.
#[test]
fn a_session_started_over_before_the_removal_keeps_its_side_worktree() {
    let f = fixture();
    let session = f.session(Stage::Landed);
    let side = f.side_worktree(&session.id);
    let asked = std::cell::Cell::new(0);

    let removed = remove_side_worktree(&side, &[], || {
        asked.set(asked.get() + 1);
        false
    });

    assert_eq!(removed, Ok(false));
    assert_eq!(asked.get(), 1);
    assert!(side.join("tracked.txt").is_file());
    assert!(f.knows(&session.id));
}

/// A folder the sweep empties is removed, and one that is not there holds
/// nothing.
#[test]
fn the_sweep_removes_a_folder_it_emptied() {
    let f = fixture();
    assert_eq!(
        sweep_side_worktrees_in(&f.store, &f.independent(), &f.clones()),
        SweepOutcome::default()
    );

    let landed = f.session(Stage::Landed);
    let outcome = sweep_side_worktrees_in(&f.store, &f.independent(), &f.clones());

    assert_eq!(outcome.removed, [landed.id]);
    assert!(!f.independent().exists());
}

/// A side worktree whose directory was deleted by hand still has an entry
/// in the clone. The sweep's prune forgets it.
#[test]
fn pruning_a_clone_forgets_a_side_worktree_whose_directory_is_gone() {
    let f = fixture();
    let session = f.session(Stage::Stopped);
    std::fs::remove_dir_all(f.side_worktree(&session.id)).unwrap();
    assert!(f.knows(&session.id));

    prune_clone(f.clone.path());

    assert!(!f.knows(&session.id));
    assert_eq!(f.worktrees(), f.clone_and_branch_worktree());
}

// ---------------------------------------------------------------------------
// Where these are called
// ---------------------------------------------------------------------------

/// Every run ends by applying the rule to where it ran: the thread of a
/// run with an agent, after the row's terminal state is written, and an
/// integration that ended without one.
#[test]
fn every_run_ends_by_applying_the_lifetime_rule() {
    let runner = include_str!("../../session_runner.rs");
    let finish = runner
        .find("        finish_session_run(\n            &config,\n            result,")
        .expect("the run thread's call");
    let after_run = runner[finish..]
        .find("independent_cleanup::remove_side_worktree_after_run(")
        .expect("the rule, after the run is finished");
    let end_of_thread = runner[finish..]
        .find("\n    });\n")
        .expect("end of the thread");
    assert!(after_run < end_of_thread);

    let integration = include_str!("../../session_runner/integration.rs");
    let end = &integration[integration
        .find("    fn end(self,")
        .expect("IntegrationRun::end")..];
    let end = &end[..end.find("\n    }\n").expect("end of function")];
    let terminal = end
        .find(".transition_from_running(")
        .expect("terminal write");
    let rule = end
        .find("independent_cleanup::remove_side_worktree_after_run(")
        .expect("the rule");
    assert!(terminal < rule);
}

/// The launch sweep runs once the branch queues have been kicked: it only
/// frees disk, and nothing waits for it.
#[test]
fn the_launch_sweep_runs_after_the_queues_are_kicked() {
    let lib = include_str!("../../lib.rs");
    let kick = lib
        .find("session_queue::kick_all_with_queued_work(")
        .expect("the startup kick");
    let sweep = lib
        .find("branches::independent_cleanup::sweep_orphaned_side_worktrees(store);")
        .expect("the sweep");
    assert!(kick < sweep);
}

/// The delete commands remove a worktree on a thread of their own.
fn wait_until_gone(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} is still there",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
