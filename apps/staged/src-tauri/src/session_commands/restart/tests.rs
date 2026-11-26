//! Tests for continuing an independent commit session after it has landed:
//! which sessions start over, the claim and what it is held to, the order
//! of the claim and the worktree against the rule that removes side
//! worktrees, what becomes of a restart that does not reach its agent, and
//! the prompt.
//!
//! The worktree tests run on a real clone with the branch's own worktree.
//! Side worktrees are laid out as Staged lays them out,
//! `…/independent/<session-id>`, in a temporary folder: nothing is made
//! where Staged keeps a project's own.
//!
//! The task that makes the worktree and starts the agent runs behind the
//! app's own handle, which no test has. What it calls is run for real
//! here, and the order it calls it in is pinned on its source.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::super::{
    continue_resume_gate, direct_restart_gate, independent_implement_slot_free, ContinueOutcome,
};
use super::*;
use crate::branches::independent_cleanup::{
    apply_lifetime_rule, sweep_side_worktrees_in, SideWorktree,
};
use crate::session_commands::INDEPENDENT_IMPLEMENT_CAP;
use crate::session_runner::SessionRegistry;
use crate::store::{CompletionReason, Session};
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

    let root = TempDir::new("independent-restart");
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

impl Fixture {
    fn row(&self, id: &str) -> Session {
        self.store.get_session(id).unwrap().unwrap()
    }

    /// The folder the tests' side worktrees are in.
    fn independent(&self) -> PathBuf {
        self.root.path().join("independent")
    }

    /// Where a test makes the side worktree of `session_id`.
    fn side_worktree(&self, session_id: &str) -> PathBuf {
        self.independent().join(session_id)
    }

    /// Where Staged makes it. Only ever a path here: the row's working
    /// directory, which a landed session's no longer exists at.
    fn recorded_side_worktree(&self, session_id: &str) -> PathBuf {
        git::independent_worktree_path_for(&self.branch.project_id, session_id).unwrap()
    }

    fn main_head(&self) -> String {
        git::get_head_sha(&self.main_worktree).unwrap()
    }

    /// A commit on the branch, made in its own worktree. Returns it.
    fn commit_on_branch(&self, file: &str, subject: &str) -> String {
        std::fs::write(self.main_worktree.join(file), format!("{subject}\n")).unwrap();
        run_git_in(&self.main_worktree, &["add", "--", file]);
        run_git_in(&self.main_worktree, &["commit", "-q", "-m", subject]);
        self.main_head()
    }

    /// An independent session whose implementation is running, with its
    /// pending commit. No worktree is made for it.
    fn implementing(&self) -> Session {
        let mut session = Session::new_running("parallel", Path::new(""))
            .with_agent("conversation-1")
            .with_provider("claude")
            .as_independent()
            .with_branch(&self.branch.id);
        session.working_dir = self
            .recorded_side_worktree(&session.id)
            .to_string_lossy()
            .into_owned();
        self.store.create_session(&session).unwrap();
        let commit = store::Commit::new_pending(&self.branch.id).with_session(&session.id);
        self.store.create_commit(&commit).unwrap();
        assert!(self
            .store
            .set_session_independent_base_sha(&session.id, &self.main_head())
            .unwrap());
        self.row(&session.id)
    }

    /// One that has landed: a commit of its own is the branch's tip and
    /// is recorded as the session's, and its run has ended.
    fn landed(&self) -> Session {
        let session = self.implementing();
        let id = session.id.as_str();
        assert!(self
            .store
            .park_independent_session_for_integration(id)
            .unwrap());
        assert!(self
            .store
            .claim_independent_session_for_integration(id)
            .unwrap());
        let landed = self.commit_on_branch(&format!("{id}.txt"), "feat: the session's commit");
        let commit = self.store.get_commit_by_session(id).unwrap().unwrap();
        assert!(self
            .store
            .complete_pending_commit_sha(&commit.id, &self.branch.id, &landed)
            .unwrap());
        assert!(self.store.mark_independent_session_integrated(id).unwrap());
        self.end(id, SessionStatus::Completed);
        self.row(id)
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

    /// The restart's claim, as every Continue makes it.
    fn claim(&self, session: &Session) -> ClaimedResume {
        continue_resume_gate(&self.store, &self.registry, session.clone())
            .unwrap()
            .expect("the landed session is claimed")
    }

    fn refused(&self, session: &Session) -> ContinueOutcome {
        continue_resume_gate(&self.store, &self.registry, session.clone())
            .unwrap()
            .expect_err("not claimed")
    }

    /// An independent session still waiting on the branch's queue to start
    /// implementing, with its pending commit.
    fn queued_implementation(&self) -> Session {
        let session = Session::new_queued("parallel, queued")
            .with_provider("claude")
            .as_independent()
            .with_branch(&self.branch.id);
        self.store.create_session(&session).unwrap();
        let commit = store::Commit::new_pending(&self.branch.id).with_session(&session.id);
        self.store.create_commit(&commit).unwrap();
        self.row(&session.id)
    }

    /// The restart's claim when the user continued the session itself.
    fn claim_directly(&self, session: &Session) -> Result<ClaimedResume, ContinueOutcome> {
        direct_restart_gate(&self.store, &self.registry, session.clone()).unwrap()
    }

    /// Where a restart of `session` makes its worktree in these tests.
    fn target(&self, session: &Session) -> RestartTarget {
        RestartTarget {
            branch: self.branch.clone(),
            main_worktree: self.main_worktree.clone(),
            side_worktree: self.side_worktree(&session.id),
        }
    }

    fn clones(&self) -> Vec<PathBuf> {
        vec![self.clone.path().to_path_buf()]
    }

    fn sweep(&self) -> crate::branches::independent_cleanup::SweepOutcome {
        sweep_side_worktrees_in(&self.store, &self.independent(), &self.clones())
    }
}

fn function_body<'a>(source: &'a str, name: &str) -> &'a str {
    let body = &source[source.find(name).unwrap_or_else(|| panic!("{name}"))..];
    &body[..body.find("\n}\n").expect("end of function")]
}

// ---------------------------------------------------------------------------
// Which sessions start over, and where
// ---------------------------------------------------------------------------

/// Only a session whose commits have landed starts over. Until then it is
/// resumed in its side worktree or sent back to the queue.
#[test]
fn only_a_landed_session_starts_its_implementation_over() {
    let f = fixture();
    assert!(restarts_implementation(&f.landed()));

    let implementing = f.implementing();
    assert!(!restarts_implementation(&implementing));
    assert!(f
        .store
        .park_independent_session_for_integration(&implementing.id)
        .unwrap());
    assert!(!restarts_implementation(&f.row(&implementing.id)));
    let serial = Session::new_running("commit", &f.main_worktree);
    assert!(!restarts_implementation(&serial));
}

/// The worktree is made again where the first one was, from the branch's
/// own worktree.
#[test]
fn the_worktree_is_made_again_at_the_path_on_the_row() {
    let f = fixture();
    let session = f.landed();

    let target = restart_target(&f.store, &session).unwrap().unwrap();

    assert_eq!(target.branch.id, f.branch.id);
    assert_eq!(target.main_worktree, f.main_worktree);
    assert_eq!(target.side_worktree, f.recorded_side_worktree(&session.id));
    assert_eq!(Path::new(&session.working_dir), target.side_worktree);
}

/// A session is not continued where its worktree could not be made, or
/// where the rest of the app would not look for it.
#[test]
fn a_session_that_cannot_get_its_worktree_back_is_not_continued() {
    let f = fixture();
    let refusal = |session: &Session| restart_target(&f.store, session).unwrap().unwrap_err();

    // Its branch was moved to another project: a new session there gets a
    // different path, and the conversation is tied to the old one.
    let mut moved = f.landed();
    moved.working_dir = f.side_worktree(&moved.id).to_string_lossy().into_owned();
    let said = refusal(&moved);
    assert!(said.contains("moved to another project"), "{said}");
    assert!(said.contains("start a new session"), "{said}");

    // Its landed commit is not recorded: nothing would tell a restart that
    // did not start from a first round that never got a worktree.
    let unrecorded = f.landed();
    f.store
        .hold_connection()
        .execute(
            "UPDATE commits SET sha = NULL WHERE session_id = ?1",
            [&unrecorded.id],
        )
        .unwrap();
    let said = refusal(&unrecorded);
    assert!(
        said.contains("no longer on its branch's timeline"),
        "{said}"
    );

    // The branch's own worktree is gone.
    let session = f.landed();
    std::fs::remove_dir_all(&f.main_worktree).unwrap();
    let said = refusal(&session);
    assert!(said.contains("has no worktree"), "{said}");
}

// ---------------------------------------------------------------------------
// The claim
// ---------------------------------------------------------------------------

/// The claim writes `running` and the implementing phase together, with
/// the base cleared, and hands back the row as it was, which is how the
/// caller knows to start it over. The branch being busy does not hold it:
/// the session works in a worktree of its own.
#[test]
fn the_gate_claims_a_landed_session_to_implement_again() {
    let f = fixture();
    let session = f.landed();
    // A serial session has the branch's worktree.
    let serial = Session::new_running("serial", &f.main_worktree).with_branch(&f.branch.id);
    f.store.create_session(&serial).unwrap();
    f.store
        .create_commit(&store::Commit::new_pending(&f.branch.id).with_session(&serial.id))
        .unwrap();

    let claim = f.claim(&session);

    assert!(restarts_implementation(&claim.session));
    let row = f.row(&session.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.owner_pid, Some(std::process::id()));
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    assert_eq!(row.independent_base_sha, None);
    assert_eq!(row.agent_id.as_deref(), Some("conversation-1"));
    assert!(restart_still_owned(&f.store, &session.id).unwrap());
    // Live for the stranded-session sweep until the claim is let go.
    assert!(f.registry.is_live(&session.id));
    drop(claim);
    assert!(!f.registry.is_live(&session.id));

    // The claim is taken once: the same request made again finds the row
    // running.
    let again = f.refused(&session);
    assert!(
        matches!(again, ContinueOutcome::Blocked { .. }),
        "{again:?}"
    );
}

/// A restarted session implements, so it takes one of the branch's
/// parallel slots and waits when they are all taken. A refusal leaves the
/// row a landed session.
#[test]
fn a_restart_is_held_to_the_parallel_cap() {
    let f = fixture();
    let session = f.landed();
    let running: Vec<_> = (0..INDEPENDENT_IMPLEMENT_CAP)
        .map(|_| f.implementing())
        .collect();

    let refused = f.refused(&session);
    assert_eq!(refused.delivery(), "blocked");
    let reason = refused.reason().unwrap();
    assert!(
        reason.contains(&format!(
            "{INDEPENDENT_IMPLEMENT_CAP} sessions working in parallel"
        )),
        "{reason}"
    );
    let row = f.row(&session.id);
    assert_eq!(row.status, SessionStatus::Completed);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrated));

    // One of them finishes its implementation, and the restart has a slot.
    assert!(f
        .store
        .park_independent_session_for_integration(&running[0].id)
        .unwrap());
    let _claim = f.claim(&session);
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        INDEPENDENT_IMPLEMENT_CAP
    );
    // It holds the slot from the claim on, before it has a worktree.
    assert!(!independent_implement_slot_free(&f.store, &f.branch.id).unwrap());
}

/// The app offers Resume on a landed row while a parallel slot is free,
/// and the session's own pane offers it always. A continue asked for there
/// is held to the cap and not to the queue's order, so an implementation
/// that is still queued does not have it refused. A project session's
/// continue and the resume at launch keep the order.
#[test]
fn a_direct_restart_does_not_wait_behind_a_queued_implementation() {
    let f = fixture();
    let session = f.landed();
    let queued = f.queued_implementation();
    assert!(independent_implement_slot_free(&f.store, &f.branch.id).unwrap());

    // In the queue's order the restart waits behind the queued row.
    let refused = f.refused(&session);
    assert_eq!(refused.delivery(), "blocked");
    let row = f.row(&session.id);
    assert_eq!(row.status, SessionStatus::Completed);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrated));

    // Asked for on the session itself, it takes the free slot.
    let claim = f
        .claim_directly(&session)
        .expect("a free slot is all a direct restart waits for");
    assert!(restarts_implementation(&claim.session));
    let row = f.row(&session.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    assert_eq!(row.independent_base_sha, None);
    // The queued row keeps its place, for the drain to start.
    assert_eq!(f.row(&queued.id).status, SessionStatus::Queued);
}

/// The cap is about the machine, so a direct restart is held to it like
/// every other start of an implementation. A refusal says so and leaves
/// the row a landed session.
#[test]
fn a_direct_restart_is_held_to_the_parallel_cap() {
    let f = fixture();
    let session = f.landed();
    let running: Vec<_> = (0..INDEPENDENT_IMPLEMENT_CAP)
        .map(|_| f.implementing())
        .collect();

    let refused = f.claim_directly(&session).expect_err("the slots are taken");
    assert_eq!(refused.delivery(), "blocked");
    let reason = refused.reason().unwrap();
    assert!(
        reason.contains(&format!(
            "{INDEPENDENT_IMPLEMENT_CAP} sessions working in parallel"
        )),
        "{reason}"
    );
    let row = f.row(&session.id);
    assert_eq!(row.status, SessionStatus::Completed);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrated));

    assert!(f
        .store
        .park_independent_session_for_integration(&running[0].id)
        .unwrap());
    let _claim = f.claim_directly(&session).expect("a slot is free");
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        INDEPENDENT_IMPLEMENT_CAP
    );
}

/// What the gate asks of any session it asks of this one, and where the
/// worktree cannot be made it says so. Nothing is claimed.
#[test]
fn the_gate_refuses_a_landed_session_it_cannot_start_over() {
    let f = fixture();

    let mut no_conversation = f.landed();
    no_conversation.agent_id = None;
    let refused = f.refused(&no_conversation);
    assert!(
        matches!(refused, ContinueOutcome::NotResumable { .. }),
        "{refused:?}"
    );

    let mut moved = f.landed();
    moved.working_dir = f.side_worktree(&moved.id).to_string_lossy().into_owned();
    let refused = f.refused(&moved);
    assert!(
        matches!(refused, ContinueOutcome::NotResumable { .. }),
        "{refused:?}"
    );
    assert!(refused
        .reason()
        .unwrap()
        .contains("moved to another project"));

    for session in [no_conversation, moved] {
        let row = f.row(&session.id);
        assert_eq!(row.status, SessionStatus::Completed);
        assert_eq!(row.independent_phase, Some(IndependentPhase::Integrated));
    }
}

// ---------------------------------------------------------------------------
// The claim, the worktree, and the rule that removes side worktrees
// ---------------------------------------------------------------------------

/// A snapshot still pinned for a landed session is from before its
/// landing. The session's next integration would take it for an attempt
/// that was never restored. The restart drops it before the session goes
/// round again, and the branch is not touched.
#[test]
fn a_snapshot_the_landing_left_pinned_is_dropped_before_the_session_starts_over() {
    let f = fixture();
    let session = f.landed();
    let id = session.id.as_str();
    std::fs::write(f.main_worktree.join("tracked.txt"), "uncommitted\n").unwrap();
    git::snapshot_uncommitted_changes(&f.main_worktree, id).unwrap();
    std::fs::write(f.main_worktree.join("tracked.txt"), "base\n").unwrap();
    let tip = f.commit_on_branch("later.txt", "feat: landed since");
    let _claim = f.claim(&session);

    let created = recreate_side_worktree(&f.store, id, &f.target(&session))
        .unwrap()
        .expect("the restart still owns its row");

    assert_eq!(
        git::pinned_integration_snapshot(&f.main_worktree, id).unwrap(),
        None
    );
    assert!(git::list_pinned_integration_snapshots(f.clone.path())
        .unwrap()
        .is_empty());
    assert_eq!(created.base_sha, tip);
    assert_eq!(f.main_head(), tip);
}

/// The run that landed the session removes its side worktree as it ends,
/// and the sweep at launch removes any a landed session left. Both ask the
/// row. With the phase written by the claim, before the worktree is made
/// again, neither takes the new one, whichever side of it they run on; and
/// the worktree is the branch as it is now.
#[test]
fn the_phase_is_written_before_the_worktree_so_the_removal_keeps_it() {
    let f = fixture();
    let session = f.landed();
    let id = session.id.as_str();
    let side = f.side_worktree(id);
    // The worktree the session landed from is still there: the run that
    // landed it has not got to its removal.
    crate::branches::create_independent_worktree(&f.main_worktree, &side).unwrap();
    std::fs::write(side.join("leftover.txt"), "from the first round\n").unwrap();
    // The branch has moved on since.
    let tip = f.commit_on_branch("later.txt", "feat: landed since");

    let _claim = f.claim(&session);
    // That run's removal, arriving after the claim and before the new
    // worktree: the row keeps what is there.
    assert_eq!(
        apply_lifetime_rule(&f.store, &side, id, &[]),
        SideWorktree::Kept
    );

    let created = recreate_side_worktree(&f.store, id, &f.target(&session))
        .unwrap()
        .expect("the restart still owns its row");

    assert_eq!(created.path, side);
    assert_eq!(created.base_sha, tip);
    assert_eq!(git::get_head_sha(&side).unwrap(), tip);
    assert!(side.join("later.txt").is_file());
    assert!(side.join(format!("{id}.txt")).is_file());
    assert!(!side.join("leftover.txt").exists());
    // The removal arriving after the new worktree, and the launch sweep.
    assert_eq!(
        apply_lifetime_rule(&f.store, &side, id, &[]),
        SideWorktree::Kept
    );
    let swept = f.sweep();
    assert_eq!(swept.kept, [id.to_string()]);
    assert!(swept.removed.is_empty() && swept.left.is_empty());
    assert!(side.join("later.txt").is_file());

    // The base is the last thing written, and ends the restart.
    assert_eq!(f.row(id).independent_base_sha, None);
    assert!(f
        .store
        .finish_independent_session_restart(id, &created.base_sha)
        .unwrap());
    assert_eq!(f.row(id).independent_base_sha.as_deref(), Some(&*tip));
    assert!(!restart_still_owned(&f.store, id).unwrap());
}

/// The other order is the one that loses the worktree: made while the row
/// still says the session has landed, it is what the removal takes for the
/// one the session gave up.
#[test]
fn a_worktree_made_before_the_phase_is_written_is_removed() {
    let f = fixture();
    let session = f.landed();
    let side = f.side_worktree(&session.id);
    crate::branches::create_independent_worktree(&f.main_worktree, &side).unwrap();

    assert_eq!(
        apply_lifetime_rule(&f.store, &side, &session.id, &[]),
        SideWorktree::Removed
    );
    assert!(!side.exists());
}

// ---------------------------------------------------------------------------
// A restart that does not reach its agent
// ---------------------------------------------------------------------------

/// A Stop while the worktree is made ends the row. The restart starts no
/// agent, and is taken back: the session is a landed session again, with
/// no worktree, and can be continued again.
#[test]
fn a_restart_stopped_while_its_worktree_was_made_is_taken_back() {
    let f = fixture();
    let session = f.landed();
    let id = session.id.as_str();
    let side = f.side_worktree(id);
    let claim = f.claim(&session);
    // The Stop's own write: no runner has the session yet.
    f.end(id, SessionStatus::Cancelled);

    let created = recreate_side_worktree(&f.store, id, &f.target(&session)).unwrap();
    assert_eq!(created, None);
    assert!(side.is_dir(), "made before the row was read again");
    // Stopped with a worktree that has no base: not resumed in place.
    let stopped = f.row(id);
    assert_eq!(
        stopped.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert!(!f
        .store
        .finish_independent_session_restart(id, &f.main_head())
        .unwrap());

    assert!(give_up(&f.store, id, &side));
    drop(claim);

    let row = f.row(id);
    assert_eq!(row.status, SessionStatus::Cancelled);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrated));
    assert_eq!(row.independent_base_sha, None);
    assert!(!side.exists());
    assert!(restarts_implementation(&row));
    let _again = f.claim(&row);
    assert_eq!(f.row(id).status, SessionStatus::Running);
}

/// A restart that failed is taken back the same way, whatever it had made.
#[test]
fn a_restart_that_failed_is_taken_back_with_or_without_a_worktree() {
    let f = fixture();

    let before_any_worktree = f.landed();
    let _claim = f.claim(&before_any_worktree);
    f.end(&before_any_worktree.id, SessionStatus::Error);
    let side = f.side_worktree(&before_any_worktree.id);
    assert!(give_up(&f.store, &before_any_worktree.id, &side));
    assert_eq!(
        f.row(&before_any_worktree.id).independent_phase,
        Some(IndependentPhase::Integrated)
    );

    let with_a_worktree = f.landed();
    let id = with_a_worktree.id.as_str();
    let _claim = f.claim(&with_a_worktree);
    let side = f.side_worktree(id);
    recreate_side_worktree(&f.store, id, &f.target(&with_a_worktree))
        .unwrap()
        .unwrap();
    f.end(id, SessionStatus::Error);
    assert!(give_up(&f.store, id, &side));
    assert_eq!(
        f.row(id).independent_phase,
        Some(IndependentPhase::Integrated)
    );
    assert!(!side.exists());
    assert!(f.main_worktree.join("tracked.txt").is_file());
}

/// A session deleted while its worktree was made has no row to put back,
/// and the delete had nothing to remove yet: what was made goes.
#[test]
fn giving_up_a_deleted_session_removes_what_was_made() {
    let f = fixture();
    let session = f.landed();
    let id = session.id.as_str();
    let side = f.side_worktree(id);
    let _claim = f.claim(&session);
    f.store.delete_session(id).unwrap();

    assert_eq!(
        recreate_side_worktree(&f.store, id, &f.target(&session)).unwrap(),
        None
    );
    assert!(side.is_dir());

    assert!(!give_up(&f.store, id, &side));
    assert!(!side.exists());
}

/// Once the base is written the session is an implementing session like
/// any other. One that then stops keeps its phase and its worktree, and is
/// continued in place.
#[test]
fn giving_up_leaves_a_restart_that_was_finished() {
    let f = fixture();
    let session = f.landed();
    let id = session.id.as_str();
    let side = f.side_worktree(id);
    let _claim = f.claim(&session);
    let created = recreate_side_worktree(&f.store, id, &f.target(&session))
        .unwrap()
        .unwrap();
    assert!(f
        .store
        .finish_independent_session_restart(id, &created.base_sha)
        .unwrap());
    f.end(id, SessionStatus::Error);

    assert!(!give_up(&f.store, id, &side));

    let row = f.row(id);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    assert_eq!(
        row.independent_base_sha.as_deref(),
        Some(&*created.base_sha)
    );
    assert!(side.join("tracked.txt").is_file());
    assert!(!restarts_implementation(&row));
}

/// A crash or a quit while the worktree was made leaves nobody to take the
/// restart back. The launch does it for the rows, ahead of the sweep that
/// removes what a landed session's row does not keep.
#[test]
fn the_launch_takes_back_a_restart_that_was_cut_off() {
    let f = fixture();
    let cut_off = f.landed();
    let id = cut_off.id.as_str();
    let side = f.side_worktree(id);
    drop(f.claim(&cut_off));
    recreate_side_worktree(&f.store, id, &f.target(&cut_off))
        .unwrap()
        .unwrap();
    // What the dead-owner recovery makes of the row.
    f.end(id, SessionStatus::Error);
    // A first round that stopped before it had a worktree is not one.
    let first_round = f.implementing();
    f.store
        .hold_connection()
        .execute(
            "UPDATE sessions SET independent_base_sha = NULL WHERE id = ?1",
            [&first_round.id],
        )
        .unwrap();
    f.end(&first_round.id, SessionStatus::Error);

    abandon_interrupted_restarts(&f.store);

    assert_eq!(
        f.row(id).independent_phase,
        Some(IndependentPhase::Integrated)
    );
    assert_eq!(
        f.row(&first_round.id).independent_phase,
        Some(IndependentPhase::Implementing)
    );
    let swept = f.sweep();
    assert_eq!(swept.removed, [id.to_string()]);
    assert!(!side.exists());
}

// ---------------------------------------------------------------------------
// The prompt
// ---------------------------------------------------------------------------

/// The agent is told what happened to its worktree, where it is and what
/// it starts at, the rules of an implementation again, and then what the
/// user sent.
#[test]
fn the_prompt_says_where_the_agent_is_and_repeats_the_rules() {
    let base = "2222222222222222222222222222222222222222";
    let prompt = restart_prompt(
        Path::new("/worktrees/independent/session-1/apps/staged"),
        base,
        "  Also rename the flag.\n",
    );

    assert!(prompt.starts_with(RESTART_RESUME_PROMPT), "{prompt}");
    for said in [
        "has been created again for this turn, at the same path, from the branch as it is now",
        "/worktrees/independent/session-1/apps/staged",
        base,
        "detached HEAD",
        "contains your earlier commits as they landed",
        "Work here again, not in the branch worktree",
        "Commit everything that is meant to land and leave this worktree clean",
        "do not amend or rewrite the ones that have landed",
        "Do not create, switch or delete branches, do not push",
        "Staged will ask you later, in this conversation, to apply the new commits",
    ] {
        assert!(prompt.contains(said), "missing {said:?} in:\n{prompt}");
    }
    assert!(
        prompt.ends_with("The user sent this to continue the session:\n\nAlso rename the flag.\n"),
        "{prompt}"
    );
}

/// The Resume button sends a fixed prompt, and a message can be empty.
/// Neither is passed on as something the user wrote.
#[test]
fn the_prompt_of_a_bare_resume_asks_the_agent_to_carry_on() {
    for message in [
        "",
        "  \n",
        crate::rate_limit_scheduler::AUTO_RETRY_RESUME_PROMPT,
    ] {
        let prompt = restart_prompt(Path::new("/side"), "abc", message);
        assert!(
            prompt.ends_with("\nContinue the work from here.\n"),
            "{prompt}"
        );
        assert!(!prompt.contains("The user sent this"), "{prompt}");
        assert!(!carries_a_message(message, &[]));
    }
    assert!(carries_a_message("", &["image-1".to_string()]));
    assert!(carries_a_message("do more", &[]));
}

// ---------------------------------------------------------------------------
// The paths that start a restart, pinned on their source
// ---------------------------------------------------------------------------

/// Every way a stopped session is run again reaches the restart before it
/// would prepare a resume in a worktree that is not there, and the claim
/// is made under the branch's launch lock after the schedule is asked.
#[test]
fn every_resume_path_starts_a_landed_session_over() {
    let source = include_str!("../../session_commands.rs");

    let resume = function_body(source, "pub(crate) async fn resume_session_for_store(");
    let restarted = resume
        .find("restart::restarts_implementation(&session) && claim == ResumeClaim::Transition")
        .expect("a resume of a landed session restarts it");
    let gated = resume
        .find("direct_restart_gate(&store, &registry, session)")
        .expect("claimed through the gate");
    let spawned = resume.find("restart::spawn_restart(").expect("spawned");
    let prepared = resume.find("prepare_resume(&store").expect("preparation");
    assert!(restarted < gated && gated < spawned && spawned < prepared);
    assert!(
        !resume[restarted..prepared].contains(".await"),
        "nothing waits between the restart's claim and its task"
    );

    let claimed = function_body(
        source,
        "pub(crate) async fn resume_claimed_session_for_store(",
    );
    let restarted = claimed
        .find("restart::restarts_implementation(&claim.session)")
        .expect("a claimed landed session restarts");
    let spawned = claimed.find("restart::spawn_restart(").expect("spawned");
    let prepared = claimed
        .find("prepare_resume(&store, &session, None, None)")
        .expect("preparation");
    assert!(restarted < spawned && spawned < prepared);
    assert!(!claimed[..prepared].contains(".await"));

    let gate = function_body(source, "fn resume_gate(");
    let write = gate
        .find("store.claim_independent_session_restart(&session.id)")
        .expect("the restart's own claim");
    let locked = gate
        .find("branch_session_launch_lock_for(&branch.id)")
        .expect("launch lock");
    let asked = gate
        .find("should_queue_branch_session_start_as(store, &branch.id, kind)?")
        .expect("schedule check");
    let asked_directly = gate
        .find("direct_restart_waits(store, &branch.id)?")
        .expect("the cap check of a direct restart");
    assert!(locked < asked_directly && asked_directly < asked);
    let claim_call = asked
        + gate[asked..]
            .find("claim()?")
            .expect("claim under the lock");
    assert!(write < locked, "the write is the claim closure's");
    assert!(locked < asked && asked < claim_call);

    let prepare = function_body(source, "async fn prepare_resume(");
    assert!(
        prepare.contains("restart::restarts_implementation(session)"),
        "a resume in place of a landed session is refused"
    );
}

/// The task makes the worktree, runs the prerun actions and plans the
/// resume, in that order, and only then writes the base. The base write is
/// the check that the row is still the restart's, so nothing may wait
/// between it and the launch: a Stop in such a wait would be lost.
#[test]
fn the_base_is_written_last_and_nothing_waits_before_the_launch() {
    let source = include_str!("../restart.rs");

    let prepare = function_body(source, "async fn prepare_restart(");
    let made = prepare
        .find("recreate_side_worktree(&store, &session_id, &target)")
        .expect("worktree");
    let prerun = prepare
        .find("run_prerun_actions_in_independent_worktree(")
        .expect("prerun actions");
    let owned = prerun
        + prepare[prerun..]
            .find("if !restart_still_owned(store, session_id)? {")
            .expect("ownership check after the prerun actions");
    let planned = prepare.find("prepare_resume(").expect("resume plan");
    assert!(made < prerun && prerun < owned && owned < planned);
    assert!(
        !prepare.contains("finish_independent_session_restart("),
        "the base is not written while anything is still to be waited for"
    );

    let run = function_body(source, "async fn run_restart(");
    let prepared = run
        .find("prepare_restart(&store, &app_handle, &session, &message).await")
        .expect("preparation");
    let based = run
        .find("store.finish_independent_session_restart(&session_id, &base_sha)")
        .expect("base write");
    let launched = based + run[based..].find("launch_resume(").expect("launch");
    assert!(prepared < based);
    assert!(
        !run[based..launched].contains(".await"),
        "`run_restart` awaits between the base write and `launch_resume(`"
    );
    // What follows a launch is the launch's to record: the task ends.
    let after_launch = &run[launched..];
    let returned = after_launch.find("return;").expect("return after launch");
    assert!(returned < after_launch.find("give_up(").expect("give up"));

    // The task is started without waiting, on the claim's own hold.
    let spawn = function_body(source, "pub(super) fn spawn_restart(");
    assert!(spawn.contains("tauri::async_runtime::spawn(run_restart("));
    assert!(spawn.contains("session_runner::emit_session_running("));
}
