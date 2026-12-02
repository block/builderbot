//! Tests for the end of an independent commit session's implementation
//! turn: which rows it applies to, what the side worktree is read as, when
//! the session parks, and what parking does to the row and the branch.

use std::path::Path;
use std::sync::Arc;

use tauri::Manager;

use super::*;
use crate::session_commands::{claim_startable_queued_sessions, independent_implement_slot_free};
use crate::session_queue::kick::{BranchQueueKicker, DrainFn, KickSource};
use crate::store::{self, CompletionReason, SessionStatus};
use crate::test_utils::TempGitRepo;

struct Fixture {
    store: Arc<Store>,
    branch: store::Branch,
}

fn fixture() -> Fixture {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&branch.project_id, "/tmp/staged-park-test-worktree")
        .with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();
    Fixture { store, branch }
}

impl Fixture {
    fn session(&self, id: &str) -> Session {
        self.store.get_session(id).unwrap().unwrap()
    }

    fn insert(&self, session: Session) -> Session {
        let session = session.with_branch(&self.branch.id);
        self.store.create_session(&session).unwrap();
        let commit = store::Commit::new_pending(&self.branch.id).with_session(&session.id);
        self.store.create_commit(&commit).unwrap();
        session
    }

    /// An independent session whose implementation turn is running in a
    /// side worktree created at `base_sha`.
    fn implementing(&self, working_dir: &Path, base_sha: &str) -> Session {
        let session = self.insert(
            Session::new_running("parallel", working_dir)
                .with_agent("agent-parallel")
                .as_independent(),
        );
        assert!(self
            .store
            .set_session_independent_base_sha(&session.id, base_sha)
            .unwrap());
        self.session(&session.id)
    }

    fn queued_implementation(&self) -> Session {
        self.insert(Session::new_queued("parallel").as_independent())
    }

    fn serial_commit(&self, status: SessionStatus) -> Session {
        self.insert(match status {
            SessionStatus::Queued => Session::new_queued("commit"),
            _ => Session::new_running("commit", Path::new("/tmp")),
        })
    }

    /// Fill the branch's parallel slots with running implementations.
    fn fill_parallel_slots(&self) -> Vec<Session> {
        let mut running = Vec::new();
        while independent_implement_slot_free(&self.store, &self.branch.id).unwrap() {
            running.push(self.implementing(Path::new("/tmp/side"), BASE));
        }
        assert!(!running.is_empty());
        running
    }
}

const BASE: &str = "1111111111111111111111111111111111111111";

/// A repository standing in for a side worktree, with the commit it was
/// created at.
fn repo_with_base_commit() -> TempGitRepo {
    let repo = TempGitRepo::new();
    repo.write_file("README.md", "base");
    repo.commit("base");
    repo
}

/// A kicker whose drain is the scheduling scan without the runner: it
/// claims the rows the branch's rules would let a drain start.
fn claiming_kicker(store: &Arc<Store>) -> Arc<BranchQueueKicker> {
    let store = Arc::clone(store);
    let drain: DrainFn = Arc::new(move |branch_id: String| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            claim_startable_queued_sessions(&store, &branch_id).map(|claimed| !claimed.is_empty())
        })
    });
    Arc::new(BranchQueueKicker::new(drain))
}

fn mock_app_with(kicker: &Arc<BranchQueueKicker>) -> tauri::App<tauri::test::MockRuntime> {
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app");
    app.manage(Arc::clone(kicker));
    app
}

// ---------------------------------------------------------------------------
// Which turns are implementation turns
// ---------------------------------------------------------------------------

/// Only a row in the implementing phase ends its turn this way: a serial
/// session never does, and an independent one stops doing so once parked.
#[test]
fn only_a_row_in_the_implementing_phase_is_an_implementing_session() {
    let f = fixture();
    let serial = f.serial_commit(SessionStatus::Running);
    assert!(implementing_session(&f.store, &serial.id).is_none());
    assert!(implementing_session(&f.store, "no-such-session").is_none());

    let implementing = f.implementing(Path::new("/tmp/side"), BASE);
    let read = implementing_session(&f.store, &implementing.id).expect("implementing");
    assert_eq!(read.independent_base_sha.as_deref(), Some(BASE));

    assert!(park_for_integration(&f.store, &implementing.id));
    assert!(implementing_session(&f.store, &implementing.id).is_none());
}

/// The hooks an implementation turn runs never include commit detection:
/// a completed turn runs the rest, any other end runs none, and a remote
/// agent lost does not link `HEAD` as it would for a serial session.
#[test]
fn an_implementation_turn_never_runs_commit_detection() {
    use super::super::{turn_artifact_hooks, TurnArtifactHooks};

    assert_eq!(
        turn_artifact_hooks(true, &CompletionReason::TurnComplete, true),
        TurnArtifactHooks::Implementation
    );
    for reason in [
        CompletionReason::RemoteAgentLost,
        CompletionReason::Crashed,
        CompletionReason::AppQuit,
        CompletionReason::Interrupted,
        CompletionReason::Unknown,
    ] {
        assert_eq!(
            turn_artifact_hooks(false, &reason, true),
            TurnArtifactHooks::Skip,
            "{reason:?}"
        );
    }

    // Commit detection is what a pre-run HEAD turns on, so the
    // implementation arm passes none.
    let source = include_str!("../../session_runner.rs");
    let arm = &source[source
        .find("TurnArtifactHooks::Implementation => Some(run_post_completion_hooks(")
        .expect("implementation arm")..];
    let arm = &arm[..arm.find(")),").expect("end of arm")];
    assert!(!arm.contains("pre_head_sha"), "{arm}");
}

// ---------------------------------------------------------------------------
// What the side worktree is read as
// ---------------------------------------------------------------------------

#[test]
fn a_turn_that_left_head_on_its_base_has_nothing_to_land() {
    let f = fixture();
    let repo = repo_with_base_commit();
    let base = repo.run_git(&["rev-parse", "HEAD"]).trim().to_string();
    let session = f.implementing(repo.path(), &base);

    assert_eq!(
        implementation_turn_end(&session, repo.path()),
        ImplementationTurnEnd::NothingToLand
    );

    // Uncommitted work is not something to land either.
    repo.write_file("scratch.txt", "left behind");
    assert_eq!(
        implementation_turn_end(&session, repo.path()),
        ImplementationTurnEnd::NothingToLand
    );
}

#[test]
fn a_turn_that_committed_is_ready_to_integrate() {
    let f = fixture();
    let repo = repo_with_base_commit();
    let base = repo.run_git(&["rev-parse", "HEAD"]).trim().to_string();
    let session = f.implementing(repo.path(), &base);

    repo.write_file("change.txt", "one");
    repo.commit("first");
    assert_eq!(
        implementation_turn_end(&session, repo.path()),
        ImplementationTurnEnd::ReadyToIntegrate
    );

    // More than one commit is one range to land, and a later turn that adds
    // none still ends with the earlier ones: the comparison is with the
    // base, not with where the turn started.
    repo.write_file("change.txt", "two");
    repo.commit("second");
    assert_eq!(
        implementation_turn_end(&session, repo.path()),
        ImplementationTurnEnd::ReadyToIntegrate
    );
}

/// A session with no base was never given a worktree, and a worktree that
/// cannot be read holds nothing that could be landed: both complete.
#[test]
fn a_missing_base_or_an_unreadable_worktree_has_nothing_to_land() {
    let f = fixture();
    let repo = repo_with_base_commit();
    let no_base = f.insert(
        Session::new_running("parallel", repo.path())
            .with_agent("agent-parallel")
            .as_independent(),
    );
    repo.write_file("change.txt", "one");
    repo.commit("first");
    assert_eq!(
        implementation_turn_end(&no_base, repo.path()),
        ImplementationTurnEnd::NothingToLand
    );

    let gone = crate::test_utils::TempDir::new("no-side-worktree");
    let session = f.implementing(gone.path(), BASE);
    assert_eq!(
        implementation_turn_end(&session, &gone.path().join("removed")),
        ImplementationTurnEnd::NothingToLand
    );
}

// ---------------------------------------------------------------------------
// When the session parks
// ---------------------------------------------------------------------------

#[test]
fn only_a_completed_turn_with_commits_and_no_stop_parks() {
    use ImplementationTurnEnd::{NothingToLand, ReadyToIntegrate};

    assert!(parks_for_integration(
        Some(ReadyToIntegrate),
        "completed",
        false
    ));
    // No commits: the session completes with no commit created.
    assert!(!parks_for_integration(
        Some(NothingToLand),
        "completed",
        false
    ));
    // Not an implementation turn that completed.
    assert!(!parks_for_integration(None, "completed", false));
    // A Stop on a turn that had already finished still means that nothing
    // further starts, and landing is further work.
    assert!(!parks_for_integration(
        Some(ReadyToIntegrate),
        "completed",
        true
    ));
    // Any other end keeps its own status: stopped, failed, rate-limited.
    for status in ["cancelled", "error", "paused"] {
        assert!(
            !parks_for_integration(Some(ReadyToIntegrate), status, false),
            "{status}"
        );
    }
}

// ---------------------------------------------------------------------------
// What parking does
// ---------------------------------------------------------------------------

/// Parking is the turn's terminal write: the row is back on the queue in
/// the awaiting-integration phase, in the place its start time gives it,
/// with its conversation, its worktree and its base; and its `commits` row
/// has recorded nothing.
#[test]
fn parking_puts_the_row_back_on_the_queue_with_everything_it_needs_to_land() {
    let f = fixture();
    let before = f.implementing(Path::new("/tmp/side"), BASE);

    assert!(park_for_integration(&f.store, &before.id));

    let parked = f.session(&before.id);
    assert_eq!(parked.status, SessionStatus::Queued);
    assert_eq!(
        parked.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(parked.created_at, before.created_at);
    assert_eq!(parked.agent_id.as_deref(), Some("agent-parallel"));
    assert_eq!(parked.working_dir, "/tmp/side");
    assert_eq!(parked.independent_base_sha.as_deref(), Some(BASE));
    assert_eq!(parked.completion_reason, None);

    let commit = f.store.get_commit_by_session(&before.id).unwrap().unwrap();
    assert!(commit.sha.is_none());

    // Its parallel slot is free.
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        0
    );
}

/// The write is a compare-and-set on the `running` row, like the terminal
/// write it stands in for: a Stop that ended the row first keeps it.
#[test]
fn parking_loses_to_a_stop_that_ended_the_row_first() {
    let f = fixture();
    let session = f.implementing(Path::new("/tmp/side"), BASE);
    f.store
        .update_session_status(
            &session.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap();

    assert!(!park_for_integration(&f.store, &session.id));

    let row = f.session(&session.id);
    assert_eq!(row.status, SessionStatus::Cancelled);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    // A serial session is never parked, whatever it is asked.
    let serial = f.serial_commit(SessionStatus::Running);
    assert!(!park_for_integration(&f.store, &serial.id));
    assert_eq!(f.session(&serial.id).status, SessionStatus::Running);
}

/// A parked session gave up a parallel slot that only a drain refills, so
/// parking kicks the branch: the implementation queued for a slot starts,
/// and the parked row waits its turn behind the branch's own work.
#[tokio::test]
async fn parking_kicks_the_branch_and_the_freed_slot_is_refilled() {
    let f = fixture();
    // The branch's worktree is busy, so nothing serial can start.
    let serial = f.serial_commit(SessionStatus::Running);
    let running = f.fill_parallel_slots();
    let waiting = f.queued_implementation();

    let kicker = claiming_kicker(&f.store);
    let app = mock_app_with(&kicker);

    // With every slot taken a kick starts nothing.
    kicker.kick(&f.branch.id, KickSource::Startup);
    kicker.wait_until_idle().await;
    assert_eq!(f.session(&waiting.id).status, SessionStatus::Queued);

    let finished = &running[0];
    assert!(park_for_integration(&f.store, &finished.id));
    announce_parked(
        app.handle(),
        &finished.id,
        Some(f.branch.id.clone()),
        Some(f.branch.project_id.clone()),
    );

    assert_eq!(
        kicker.kicked().last(),
        Some(&(f.branch.id.clone(), KickSource::IndependentParked))
    );
    kicker.wait_until_idle().await;

    let started = f.session(&waiting.id);
    assert_eq!(started.status, SessionStatus::Running);
    assert_eq!(
        started.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    // The parked row is queued behind the commit at work in the branch's
    // worktree, still waiting.
    let parked = f.session(&finished.id);
    assert_eq!(parked.status, SessionStatus::Queued);
    assert_eq!(
        parked.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(f.session(&serial.id).status, SessionStatus::Running);
}

/// A session with no branch on its run config has no queue to kick; the
/// announcement still goes out.
#[test]
fn announcing_a_parked_session_without_a_branch_kicks_nothing() {
    let kicker = Arc::new(BranchQueueKicker::recording());
    let app = mock_app_with(&kicker);
    announce_parked(app.handle(), "session", None, None);
    assert!(kicker.kicked().is_empty());
}

// ---------------------------------------------------------------------------
// Where the turn's end does it
// ---------------------------------------------------------------------------

/// The body of `record_run_end`, the part of a run's end that records it
/// (`finish_session_run` calls it once, before it deregisters).
fn record_run_end_body() -> &'static str {
    let source = include_str!("../run_end.rs");
    let start = "pub(super) fn record_run_end(";
    let body = &source[source.find(start).expect(start)..];
    &body[..body.find("\n}\n").expect("end of record_run_end")]
}

/// The order a run's end works in. The phase is read before the hooks,
/// which must not link the side worktree's `HEAD`. Parking is decided
/// after the late-Stop check and written where the terminal write would
/// be. The announcement and the kick wait for the registry entry to go, so
/// a drain that claims the parked row registers under a free id. The entry
/// goes in one of two `late_stop` steps, whichever the run's end takes
/// (a parked row is not paused, so it takes `end_finished_run`), and each
/// deregisters before it does anything else. And
/// `finish_session_run` returns there: a parked session has no completion
/// side effects, no terminal event, and no follow-up message drained,
/// since a resume would take the row out of the queue it has just joined.
#[test]
fn finish_session_run_parks_in_place_of_the_terminal_write_and_then_stops() {
    let recorded = record_run_end_body();
    let source = include_str!("../../session_runner.rs");
    let start = "fn finish_session_run(";
    let body = &source[source.find(start).expect(start)..];
    let body = &body[..body.find("\n}\n").expect("end of finish_session_run")];
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));
    let recorded_at = |needle: &str| recorded.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let phase_read = recorded_at("independent::implementing_session(");
    let hooks = recorded_at("let hooks = detect_turn_artifacts(");
    let turn_end = recorded_at("independent::implementation_turn_end(");
    let mark_finished = recorded_at("registry.mark_finished(");
    let decided = recorded_at("independent::parks_for_integration(");
    let parked = recorded_at("independent::park_for_integration(");
    let terminal_write = recorded_at(".transition_from_running(");
    let record = at("run_end::record_run_end(");
    let paused_deregistered = at("late_stop::deregister_paused_run(");
    let deregistered = at("late_stop::end_finished_run(");
    let announced = at("independent::announce_parked(");
    let terminal_event = at("emit_status(");

    assert!(phase_read < hooks && hooks < turn_end);
    assert!(turn_end < mark_finished && mark_finished < decided);
    assert!(decided < parked && parked < terminal_write);
    assert!(record < paused_deregistered && paused_deregistered < deregistered);
    assert!(deregistered < announced && announced < terminal_event);

    // Each step takes the entry out of the registry first.
    let late_stop = include_str!("../late_stop.rs");
    let step = |start: &str| {
        let step = &late_stop[late_stop.find(start).expect(start)..];
        &step[..step.find("\n}\n").expect("end of the step")]
    };
    let finished = step("pub(super) fn end_finished_run<");
    let entry_gone = finished
        .find("deregister_finished_run(")
        .expect("end_finished_run deregisters");
    assert!(entry_gone < finished.find("run_ended(").expect("run_ended"));
    assert!(step("pub(super) fn deregister_finished_run(")
        .contains(".deregister_reporting_cancellation_of(session_id, epoch)"));
    assert!(step("pub(super) fn deregister_paused_run<")
        .contains(".deregister_reporting_cancellation_of(session_id, epoch)"));

    let after_announce = &body[announced..];
    let returned = after_announce
        .find("return;")
        .expect("return after announce");
    for later in [
        "emit_status(",
        "drain_queued_after_terminal_state(",
        "run_completion_side_effects",
    ] {
        if let Some(later_at) = after_announce.find(later) {
            assert!(
                returned < later_at,
                "`{later}` must not run for a parked session"
            );
        }
    }
    // Only a park that won its write stops there; a lost one is a turn
    // something else ended, and goes on like any lost terminal write.
    assert!(body[deregistered..announced].contains("if parks_for_integration && transitioned {"));
}

// ---------------------------------------------------------------------------
// A continued round that left nothing
// ---------------------------------------------------------------------------

impl Fixture {
    /// A session that landed `landed`, was continued, and is implementing
    /// again in a side worktree created at `base_sha`.
    fn implementing_again(&self, working_dir: &Path, base_sha: &str, landed: &str) -> Session {
        let session = self.implementing(working_dir, base_sha);
        let commit = self
            .store
            .get_commit_by_session(&session.id)
            .unwrap()
            .unwrap();
        assert!(self
            .store
            .complete_pending_commit_sha(&commit.id, &self.branch.id, landed)
            .unwrap());
        session
    }
}

const COMPLETED: &str = "completed";

/// Only a completed turn that no Stop reached, with no commit to land and
/// a clean worktree, left nothing. Uncommitted work is something: the
/// session keeps its worktree for it, as a first round's does.
#[test]
fn only_a_clean_worktree_on_its_base_was_left_with_nothing() {
    let f = fixture();
    let repo = repo_with_base_commit();
    let base = repo.run_git(&["rev-parse", "HEAD"]).trim().to_string();
    let session = f.implementing_again(repo.path(), &base, BASE);
    let nothing = Some(ImplementationTurnEnd::NothingToLand);
    let left = |turn_end, status: &str, stopped| {
        left_nothing_behind(turn_end, status, stopped, &session, repo.path())
    };

    assert!(left(nothing, COMPLETED, false));
    // A Stop keeps the session as it is, whatever the turn made of it.
    assert!(!left(nothing, COMPLETED, true));
    assert!(!left(nothing, "cancelled", false));
    assert!(!left(nothing, "error", false));
    // A turn that did not complete was not read, and one with commits parks.
    assert!(!left(None, COMPLETED, false));
    assert!(!left(
        Some(ImplementationTurnEnd::ReadyToIntegrate),
        COMPLETED,
        false
    ));

    // Untracked, modified or staged: each is work the agent left there.
    repo.write_file("scratch.txt", "left behind");
    assert!(!left(nothing, COMPLETED, false));
    std::fs::remove_file(repo.path().join("scratch.txt")).unwrap();
    assert!(left(nothing, COMPLETED, false));
    repo.write_file("README.md", "edited");
    assert!(!left(nothing, COMPLETED, false));
    repo.run_git(&["add", "README.md"]);
    assert!(!left(nothing, COMPLETED, false));
}

/// "Nothing to land" is also the answer for a worktree that cannot be
/// read and for a session with no base. Neither is known to hold nothing,
/// so neither is given up.
#[test]
fn a_worktree_that_cannot_be_read_was_not_left_with_nothing() {
    let f = fixture();
    let gone = Path::new("/nonexistent/independent/session-1");
    let unreadable = f.implementing_again(gone, BASE, BASE);
    let nothing = Some(ImplementationTurnEnd::NothingToLand);
    assert!(!left_nothing_behind(
        nothing,
        COMPLETED,
        false,
        &unreadable,
        gone
    ));

    let repo = repo_with_base_commit();
    let mut no_base = f.implementing_again(
        repo.path(),
        BASE,
        "2222222222222222222222222222222222222222",
    );
    no_base.independent_base_sha = None;
    assert!(!left_nothing_behind(
        nothing,
        COMPLETED,
        false,
        &no_base,
        repo.path()
    ));
}

/// A session that had landed goes back to the integrated phase, still
/// `running` for the terminal write that follows. With the phase back it
/// no longer counts as implementing, or as unlanded work on its branch.
#[test]
fn a_continued_round_that_left_nothing_is_a_landed_session_again() {
    let f = fixture();
    let session = f.implementing_again(Path::new("/tmp/side"), BASE, BASE);

    assert!(return_to_integrated(&f.store, &session.id));

    let row = f.session(&session.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrated));
    assert!(implementing_session(&f.store, &session.id).is_none());
    assert!(f
        .store
        .get_unlanded_independent_sessions_for_branch(&f.branch.id)
        .unwrap()
        .is_empty());
    assert!(f
        .store
        .transition_from_running(
            &session.id,
            SessionStatus::Completed,
            None,
            Some(&CompletionReason::TurnComplete),
        )
        .unwrap());
    // Asked again, there is nothing to move.
    assert!(!return_to_integrated(&f.store, &session.id));
}

/// A session on its first round has never landed. Ending with nothing, it
/// stays implementing, with its worktree and its pending commit.
#[test]
fn a_first_round_that_left_nothing_stays_implementing() {
    let f = fixture();
    let session = f.implementing(Path::new("/tmp/side"), BASE);

    assert!(!return_to_integrated(&f.store, &session.id));

    assert_eq!(
        f.session(&session.id).independent_phase,
        Some(IndependentPhase::Implementing)
    );
}

/// The end of a run asks after the late-Stop check, on the way to the
/// terminal write, and only where the session does not park or pause: the
/// row has to be `running` for the phase to move, and what ends it is the
/// ordinary write.
#[test]
fn finish_session_run_returns_the_session_before_its_terminal_write() {
    let source = include_str!("../../session_runner.rs");
    let body = record_run_end_body();
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let decided = at("independent::parks_for_integration(");
    let parked = at("independent::park_for_integration(");
    let asked = at("independent::left_nothing_behind(");
    let returned = at("independent::return_to_integrated(");
    let terminal_write = at(".transition_from_running(");

    assert!(decided < parked && parked < asked);
    assert!(asked < returned && returned < terminal_write);
    assert!(body[asked..returned].contains("cancel_token.is_cancelled()"));
    // The worktree is not removed there: the rule that removes side
    // worktrees is applied once the run has ended, and reads the phase.
    let finish = &source[source.find("\nfn finish_session_run(").unwrap()..];
    let finish = &finish[..finish.find("\n}\n").unwrap()];
    assert!(!body.contains("remove_side_worktree_after_run("));
    assert!(!finish.contains("remove_side_worktree_after_run("));
    let run_end = source
        .find("independent_cleanup::remove_side_worktree_after_run(")
        .expect("the removal at the end of a run");
    assert!(source.find("\nfn finish_session_run(").unwrap() > run_end);
}
