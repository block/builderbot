//! Tests for "Start in parallel": which rows it takes, what it refuses and
//! with what reason, the harness it pins, and its claim against the drain
//! and the parallel cap.
//!
//! The start that follows the claim runs behind a real `AppHandle` (the
//! side worktree, the agent), which no test here has. It is the start of a
//! queued implementation, tested where that is. What this command adds to it
//! is pinned on its source at the end.

use std::cell::Cell;
use std::path::Path;
use std::sync::{Arc, Barrier};

use rusqlite::params;

use super::super::{
    branch_session_launch_lock_for, claim_startable_queued_sessions, embed_launch_context,
    BranchSessionLaunchContext, QueuedSessionStartMode, INDEPENDENT_IMPLEMENT_CAP,
};
use super::*;
use crate::project_transfer::{self, TransferDirection, TRANSFER_IN_PROGRESS};
use crate::store::{CompletionReason, IndependentPhase, PipelineKind, SessionStatus};

/// The agent a session without a provider is taken to run on in these tests.
const INSTALLED: &str = "codex";

struct Fixture {
    store: Arc<Store>,
    branch: store::Branch,
    /// The next `created_at`, so the queue order of the rows a test makes is
    /// the order it made them in, whatever the clock's resolution.
    next_created_at: Cell<i64>,
}

fn fixture_for(branch: impl FnOnce(&store::Project) -> store::Branch, remote: bool) -> Fixture {
    let store = Arc::new(Store::in_memory().unwrap());
    let mut project = store::Project::new("owner/repo");
    if remote {
        project.location = store::ProjectLocation::Remote;
    }
    store.create_project(&project).unwrap();
    let branch = branch(&project);
    store.create_branch(&branch).unwrap();
    Fixture {
        store,
        branch,
        next_created_at: Cell::new(1_000),
    }
}

/// A local branch with a worktree: somewhere a session can start.
fn fixture() -> Fixture {
    let f = unprovisioned_fixture();
    let workdir = store::Workdir::new(&f.branch.project_id, "/tmp/staged-convert-test-worktree")
        .with_branch(&f.branch.id);
    f.store.create_workdir(&workdir).unwrap();
    f
}

/// A local branch whose worktree has not been made yet.
fn unprovisioned_fixture() -> Fixture {
    fixture_for(
        |project| store::Branch::new(&project.id, "feature", "main"),
        false,
    )
}

/// A remote branch whose workspace is up.
fn remote_fixture() -> Fixture {
    fixture_for(
        |project| {
            let mut branch = store::Branch::new_remote(&project.id, "feature", "main", "workspace");
            branch.workspace_status = Some(store::WorkspaceStatus::Running);
            branch
        },
        true,
    )
}

impl Fixture {
    fn insert(&self, session: store::Session) -> store::Session {
        let session = session.with_branch(&self.branch.id);
        self.store.create_session(&session).unwrap();
        let created_at = self.next_created_at.get();
        self.next_created_at.set(created_at + 1_000);
        self.store
            .hold_connection()
            .execute(
                "UPDATE sessions SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![created_at, session.id],
            )
            .unwrap();
        self.session(&session.id)
    }

    fn with_status(&self, prompt: &str, status: SessionStatus) -> store::Session {
        match status {
            SessionStatus::Queued => store::Session::new_queued(prompt),
            SessionStatus::Running => {
                store::Session::new_running(prompt, Path::new("/tmp")).with_agent("agent-live")
            }
            other => panic!("unsupported fixture status: {}", other.as_str()),
        }
    }

    fn link_commit(&self, session: &store::Session) {
        let commit = store::Commit::new_pending(&self.branch.id).with_session(&session.id);
        self.store.create_commit(&commit).unwrap();
    }

    /// An ordinary commit session, in the branch's own worktree.
    fn serial_commit(&self, status: SessionStatus) -> store::Session {
        let session = self.insert(self.with_status("make the change", status));
        self.link_commit(&session);
        session
    }

    /// The row "Start in parallel" is for: a commit session waiting on the
    /// queue that has never started.
    fn queued_commit(&self) -> store::Session {
        self.serial_commit(SessionStatus::Queued)
    }

    /// A queued commit session that names its own harness.
    fn queued_commit_on(&self, provider: &str) -> store::Session {
        let session =
            self.insert(store::Session::new_queued("make the change").with_provider(provider));
        self.link_commit(&session);
        session
    }

    fn note(&self, status: SessionStatus) -> store::Session {
        let session = self.insert(self.with_status("note", status));
        let note = store::Note::new(&self.branch.id, "note", "").with_session(&session.id);
        self.store.create_note(&note).unwrap();
        session
    }

    fn review(&self) -> store::Session {
        let session = self.insert(store::Session::new_queued("review"));
        let review = store::Review::new(&self.branch.id, "abc123", store::ReviewScope::Branch)
            .with_session(&session.id);
        self.store.create_review(&review).unwrap();
        session
    }

    /// A queued pipeline. A rebase and a squash are found through the
    /// pending commit they make; a push and a pull by the row's branch.
    fn pipeline(&self, kind: PipelineKind) -> store::Session {
        let makes_a_commit = matches!(kind, PipelineKind::Rebase | PipelineKind::Squash);
        let mut session = store::Session::new_queued("pipeline");
        session.pipeline = Some(store::PipelineExecution::from_steps(&[]).with_kind(kind));
        let session = self.insert(session);
        if makes_a_commit {
            self.link_commit(&session);
        }
        session
    }

    /// An independent commit session in the implementing phase: waiting to
    /// start (`Queued`) or at work in its side worktree (`Running`).
    fn independent(&self, status: SessionStatus) -> store::Session {
        let session = self.insert(self.with_status("parallel", status).as_independent());
        self.link_commit(&session);
        session
    }

    /// An independent session whose implementation is finished: parked on
    /// the queue, waiting to integrate.
    fn awaiting_integration(&self) -> store::Session {
        let session = self.independent(SessionStatus::Running);
        assert!(self
            .store
            .park_independent_session_for_integration(&session.id)
            .unwrap());
        self.session(&session.id)
    }

    /// A serial commit session that ran, was cut short by a quit, and was put
    /// back on the queue by launch resume with its conversation.
    fn requeued_after_a_quit(&self) -> store::Session {
        let session = self.serial_commit(SessionStatus::Running);
        assert!(self
            .store
            .transition_from_running(
                &session.id,
                SessionStatus::Cancelled,
                None,
                Some(&CompletionReason::AppQuit),
            )
            .unwrap());
        assert!(self
            .store
            .transition_app_quit_to_queued(&session.id)
            .unwrap());
        self.session(&session.id)
    }

    fn stopped(&self, session: &store::Session) -> store::Session {
        self.store
            .update_session_status(
                &session.id,
                SessionStatus::Cancelled,
                None,
                Some(&CompletionReason::Interrupted),
            )
            .unwrap();
        self.session(&session.id)
    }

    /// Take every parallel slot the branch has.
    fn fill_the_parallel_slots(&self) {
        while self.implementing() < INDEPENDENT_IMPLEMENT_CAP {
            self.independent(SessionStatus::Running);
        }
    }

    fn session(&self, id: &str) -> store::Session {
        self.store.get_session(id).unwrap().unwrap()
    }

    fn implementing(&self) -> usize {
        self.store
            .count_implementing_sessions_for_branch(&self.branch.id)
            .unwrap()
    }

    /// One drain of the branch's queue: the ids it started, in order.
    fn drain(&self) -> Vec<String> {
        claim_startable_queued_sessions(&self.store, &self.branch.id).unwrap()
    }

    /// The first look, with [`INSTALLED`] as the first agent installed.
    fn prepare(&self, session_id: &str) -> Result<PreparedConversion, String> {
        self.prepare_with(session_id, None, Some(INSTALLED))
    }

    fn prepare_with(
        &self,
        session_id: &str,
        provider: Option<&str>,
        installed: Option<&str>,
    ) -> Result<PreparedConversion, String> {
        prepare_conversion(
            &self.store,
            &self.branch.id,
            session_id,
            provider.map(str::to_string),
            || installed.map(str::to_string),
        )
    }

    /// The whole conversion up to the handoff: the first look, then the
    /// claim, as `start_queued_implementation` makes it.
    fn convert(&self, session_id: &str) -> Result<QueuedSessionStart, String> {
        self.prepare(session_id)?.claim.claim(&self.store)
    }

    /// The claim's own checks, for a row the first look would have refused:
    /// what a conversion finds when the row or the branch changed after it
    /// looked.
    fn claim_only(&self, session: &store::Session) -> Result<(), String> {
        let launch_lock = branch_session_launch_lock_for(&self.branch.id);
        let _guard = launch_lock.lock().unwrap();
        claim_conversion(
            &self.store,
            &self.branch.id,
            &session.id,
            &Conversion {
                expected_agent_id: session.agent_id.clone(),
                provider: INSTALLED.to_string(),
            },
        )
    }

    /// Both the first look and the claim refuse `session` with `reason`, and
    /// neither writes anything.
    #[track_caller]
    fn assert_refused(&self, session: &store::Session, reason: &str) {
        let before = self.session(&session.id);
        let implementing = self.implementing();

        let first_look = self.prepare(&session.id).map(|_| ()).unwrap_err();
        assert_eq!(first_look, reason, "the first look");
        let claim = self.claim_only(&before).unwrap_err();
        assert_eq!(claim, reason, "the claim");

        assert_eq!(
            snapshot(&self.session(&session.id)),
            snapshot(&before),
            "the row is as it was"
        );
        assert_eq!(self.implementing(), implementing);
    }
}

/// Everything a row holds, to tell whether a refusal wrote to it.
fn snapshot(session: &store::Session) -> String {
    format!("{session:?}")
}

fn id_list(sessions: &[&store::Session]) -> Vec<String> {
    sessions.iter().map(|session| session.id.clone()).collect()
}

/// The body of `name` in `source`: from its signature to the first line
/// that closes a top-level item.
fn function_body<'a>(source: &'a str, name: &str) -> &'a str {
    let body = &source[source.find(name).unwrap_or_else(|| panic!("{name}"))..];
    &body[..body.find("\n}\n").expect("end of function")]
}

// ── The conversion ──────────────────────────────────────────────────────────

/// The row is converted and claimed in one step: it is running, in the
/// implementing phase, on the harness that was checked, and it holds a
/// parallel slot. What it was asked to do is what it was queued with.
#[test]
fn a_queued_serial_commit_is_converted_and_claimed_in_one_step() {
    let f = fixture();
    // The branch is busy: the session was queued behind this.
    f.serial_commit(SessionStatus::Running);
    let queued = f.queued_commit();

    let prepared = f.prepare(&queued.id).unwrap();
    assert_eq!(prepared.provider, INSTALLED);
    assert_eq!(prepared.session.provider.as_deref(), Some(INSTALLED));
    assert_eq!(
        prepared.session.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    // The first look writes nothing.
    assert_eq!(snapshot(&f.session(&queued.id)), snapshot(&queued));

    assert_eq!(
        prepared.claim.claim(&f.store),
        Ok(QueuedSessionStart::Started)
    );

    let row = f.session(&queued.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    assert_eq!(row.provider.as_deref(), Some(INSTALLED));
    assert_eq!(row.prompt, queued.prompt);
    assert_eq!(row.agent_id, None);
    assert_eq!(row.created_at, queued.created_at);
    assert_eq!(f.implementing(), 1);
}

/// It is the user's pick, so it does not wait for the serial rule or for
/// the queue ahead of it: only for a parallel slot.
#[test]
fn a_conversion_starts_beside_whatever_the_branch_is_doing() {
    let f = fixture();
    f.serial_commit(SessionStatus::Running);
    f.queued_commit();
    f.independent(SessionStatus::Running);
    let last = f.queued_commit();

    assert_eq!(f.convert(&last.id), Ok(QueuedSessionStart::Started));
    assert_eq!(f.implementing(), 2);
}

/// Once converted, the session is an independent one to everything that
/// looks at it: a second conversion is refused as one.
#[test]
fn a_converted_session_is_not_converted_twice() {
    let f = fixture();
    let queued = f.queued_commit();
    assert_eq!(f.convert(&queued.id), Ok(QueuedSessionStart::Started));

    let converted = f.session(&queued.id);
    f.assert_refused(&converted, ALREADY_INDEPENDENT);
    assert_eq!(f.implementing(), 1);
}

// ── The rows it refuses ─────────────────────────────────────────────────────

/// Only a commit session makes commits to land. Everything else that waits
/// on a branch's queue is refused, and left where it was.
#[test]
fn a_session_that_is_not_a_commit_session_is_refused() {
    let f = fixture();
    // Something for the rows to be queued behind.
    f.serial_commit(SessionStatus::Running);

    let rows = [
        f.note(SessionStatus::Queued),
        f.review(),
        f.pipeline(PipelineKind::Rebase),
        f.pipeline(PipelineKind::Squash),
        f.pipeline(PipelineKind::Push),
        f.pipeline(PipelineKind::Pull),
    ];
    for row in &rows {
        f.assert_refused(row, ONLY_A_COMMIT_SESSION_RUNS_IN_PARALLEL);
    }
}

/// A session that is independent already is told so in every phase and
/// state it can be found in: waiting to implement, implementing, stopped,
/// waiting to integrate.
#[test]
fn a_session_that_is_already_independent_is_refused() {
    let f = fixture();
    let rows = [
        f.independent(SessionStatus::Queued),
        f.independent(SessionStatus::Running),
        f.stopped(&f.independent(SessionStatus::Running)),
        f.awaiting_integration(),
    ];
    for row in &rows {
        f.assert_refused(row, ALREADY_INDEPENDENT);
    }
}

/// A queued row is not always a fresh start. One that ran before a quit and
/// was put back on the queue will resume its conversation, and what it did
/// is in the branch's worktree.
#[test]
fn a_requeued_session_with_a_conversation_is_refused() {
    let f = fixture();
    let requeued = f.requeued_after_a_quit();
    assert_eq!(requeued.status, SessionStatus::Queued);
    assert_eq!(requeued.independent_phase, None);

    f.assert_refused(&requeued, ALREADY_RAN);
}

/// A serial session that is no longer waiting: at work in the branch's
/// worktree, or stopped.
#[test]
fn a_session_that_is_not_queued_is_refused() {
    let f = fixture();
    let running = f.serial_commit(SessionStatus::Running);
    f.assert_refused(&running, ALREADY_STARTED);

    let stopped = f.stopped(&running);
    f.assert_refused(
        &stopped,
        &format!("Session {} is no longer queued", stopped.id),
    );
}

/// A row of another branch, one that no artifact points at, and one that
/// does not exist.
#[test]
fn a_session_that_is_not_this_branchs_is_refused() {
    let f = fixture();
    let other = store::Branch::new(&f.branch.project_id, "other", "main");
    f.store.create_branch(&other).unwrap();
    let elsewhere = store::Session::new_queued("make the change").with_branch(&other.id);
    f.store.create_session(&elsewhere).unwrap();
    f.store
        .create_commit(&store::Commit::new_pending(&other.id).with_session(&elsewhere.id))
        .unwrap();
    f.assert_refused(
        &elsewhere,
        &format!(
            "Session {} does not belong to branch {}",
            elsewhere.id, f.branch.id
        ),
    );

    let unlinked = f.insert(store::Session::new_queued("make the change"));
    f.assert_refused(
        &unlinked,
        &format!("Session {} has no linked artifact", unlinked.id),
    );

    assert_eq!(
        f.prepare("no-such-session").map(|_| ()).unwrap_err(),
        "Session not found: no-such-session"
    );
}

// ── The branch and the harness ──────────────────────────────────────────────

/// A remote branch has one clone and no worktrees. The claim asks too: the
/// branch may have been transferred after the first look.
#[test]
fn a_remote_branch_is_refused() {
    let f = remote_fixture();
    let queued = f.queued_commit();

    let refusal = independent_mode_refusal(&f.branch).expect("a remote branch is refused");
    f.assert_refused(&queued, refusal);
}

/// The harness is decided as for a new independent start: one that has not
/// been seen to land commits from a side worktree is refused, and so is a
/// machine with no agent to run the session on.
#[test]
fn a_harness_that_cannot_run_in_parallel_is_refused() {
    let f = fixture();

    let on_amp = f.queued_commit_on("amp");
    let refused = f.prepare(&on_amp.id).map(|_| ()).unwrap_err();
    assert!(
        refused.contains("not available with the `amp` agent"),
        "{refused}"
    );
    // The row names its harness, so one the caller offers does not replace
    // it: the session would run on a harness it was not started with.
    let refused = f
        .prepare_with(&on_amp.id, Some("claude"), Some(INSTALLED))
        .map(|_| ())
        .unwrap_err();
    assert!(
        refused.contains("not available with the `amp` agent"),
        "{refused}"
    );
    assert_eq!(snapshot(&f.session(&on_amp.id)), snapshot(&on_amp));

    let no_provider = f.queued_commit();
    let refused = f
        .prepare_with(&no_provider.id, None, None)
        .map(|_| ())
        .unwrap_err();
    assert!(
        refused.contains("no installed agent was found"),
        "{refused}"
    );
    let refused = f
        .prepare_with(&no_provider.id, None, Some("amp"))
        .map(|_| ())
        .unwrap_err();
    assert!(
        refused.contains("not available with the `amp` agent"),
        "{refused}"
    );
    assert_eq!(
        snapshot(&f.session(&no_provider.id)),
        snapshot(&no_provider)
    );
    assert_eq!(f.implementing(), 0);
}

/// The harness that was checked is the one that runs: the row's own, else
/// the caller's, else the first one installed. It is pinned on the row by
/// the claim.
#[test]
fn the_harness_that_was_checked_is_pinned_on_the_row() {
    let f = fixture();
    let pinned = |session: &store::Session, provider: Option<&str>| {
        let prepared = f
            .prepare_with(&session.id, provider, Some(INSTALLED))
            .unwrap();
        assert_eq!(
            prepared.claim.claim(&f.store),
            Ok(QueuedSessionStart::Started)
        );
        assert_eq!(
            f.session(&session.id).provider.as_deref(),
            Some(prepared.provider.as_str())
        );
        prepared.provider
    };

    // The row's own, whatever the caller names.
    assert_eq!(
        pinned(&f.queued_commit_on("claude"), Some("goose")),
        "claude"
    );
    // The caller's, for a row that names none.
    assert_eq!(pinned(&f.queued_commit(), Some("goose")), "goose");
    // The first one installed, which a session without a provider runs on.
    assert_eq!(pinned(&f.queued_commit(), None), INSTALLED);
}

/// The session is started at once or not at all. A branch that could only
/// queue it refuses it: no worktree yet, a transfer under way, or every
/// parallel slot taken.
#[test]
fn a_branch_that_could_not_start_it_now_refuses_it() {
    let unprovisioned = unprovisioned_fixture();
    let queued = unprovisioned.queued_commit();
    unprovisioned.assert_refused(&queued, BRANCH_STILL_BEING_SET_UP);

    let transferring = fixture();
    let queued = transferring.queued_commit();
    let transfer = project_transfer::begin(
        &transferring.branch.project_id,
        "transfer",
        TransferDirection::ToRemote,
        vec![transferring.branch.id.clone()],
    )
    .unwrap();
    transferring.assert_refused(&queued, TRANSFER_IN_PROGRESS);
    drop(transfer);
    assert_eq!(
        transferring.convert(&queued.id),
        Ok(QueuedSessionStart::Started)
    );

    let full = fixture();
    let queued = full.queued_commit();
    full.fill_the_parallel_slots();
    full.assert_refused(&queued, &independent_implement_cap_message());
    assert_eq!(full.implementing(), INDEPENDENT_IMPLEMENT_CAP);
}

/// A slot that comes free is a slot the conversion may have.
#[test]
fn a_conversion_refused_for_the_cap_succeeds_when_a_slot_is_free() {
    let f = fixture();
    let queued = f.queued_commit();
    let running: Vec<_> = (0..INDEPENDENT_IMPLEMENT_CAP)
        .map(|_| f.independent(SessionStatus::Running))
        .collect();
    assert_eq!(
        f.convert(&queued.id),
        Err(independent_implement_cap_message())
    );

    assert!(f
        .store
        .park_independent_session_for_integration(&running[0].id)
        .unwrap());
    assert_eq!(f.convert(&queued.id), Ok(QueuedSessionStart::Started));
    assert_eq!(f.implementing(), INDEPENDENT_IMPLEMENT_CAP);
}

// ── The claim, after the first look ─────────────────────────────────────────

/// The first look awaits before the claim. Whatever happened to the row or
/// the branch in between is found under the launch lock, and the conversion
/// is refused with the reason and without a write.
#[test]
fn the_claim_asks_again_about_the_row_and_the_branch() {
    // The slots were taken.
    let f = fixture();
    let queued = f.queued_commit();
    let prepared = f.prepare(&queued.id).unwrap();
    f.fill_the_parallel_slots();
    assert_eq!(
        prepared.claim.claim(&f.store),
        Err(independent_implement_cap_message())
    );
    assert_eq!(snapshot(&f.session(&queued.id)), snapshot(&queued));

    // The drain started it as the serial session it was.
    let f = fixture();
    let queued = f.queued_commit();
    let prepared = f.prepare(&queued.id).unwrap();
    assert_eq!(f.drain(), id_list(&[&queued]));
    let started = f.session(&queued.id);
    assert_eq!(
        prepared.claim.claim(&f.store),
        Err(ALREADY_STARTED.to_string())
    );
    assert_eq!(snapshot(&f.session(&queued.id)), snapshot(&started));
    assert_eq!(started.independent_phase, None);
    assert_eq!(f.implementing(), 0);

    // It was stopped while it waited.
    let f = fixture();
    let queued = f.queued_commit();
    let prepared = f.prepare(&queued.id).unwrap();
    let stopped = f.stopped(&queued);
    assert_eq!(
        prepared.claim.claim(&f.store),
        Err(format!("Session {} is no longer queued", queued.id))
    );
    assert_eq!(snapshot(&f.session(&queued.id)), snapshot(&stopped));

    // It was deleted.
    let f = fixture();
    let queued = f.queued_commit();
    let prepared = f.prepare(&queued.id).unwrap();
    f.store.delete_session(&queued.id).unwrap();
    assert_eq!(
        prepared.claim.claim(&f.store),
        Err(format!("Session not found: {}", queued.id))
    );

    // A transfer of the branch began.
    let f = fixture();
    let queued = f.queued_commit();
    let prepared = f.prepare(&queued.id).unwrap();
    let _transfer = project_transfer::begin(
        &f.branch.project_id,
        "transfer",
        TransferDirection::ToRemote,
        vec![f.branch.id.clone()],
    )
    .unwrap();
    assert_eq!(
        prepared.claim.claim(&f.store),
        Err(TRANSFER_IN_PROGRESS.to_string())
    );
    assert_eq!(snapshot(&f.session(&queued.id)), snapshot(&queued));
}

/// The write takes the row only as it was read. A row that still passes
/// every check but is not the one the first look saw is left alone.
#[test]
fn a_row_that_changed_under_the_conversion_is_left_alone() {
    let f = fixture();
    let queued = f.queued_commit();
    let prepared = f.prepare(&queued.id).unwrap();
    // An immediate start's placeholder is not a conversation, so the row is
    // still a fresh start. It is not the row that was looked at.
    f.store
        .set_agent_session_id(
            &queued.id,
            &super::super::new_pending_branch_start_agent_id(),
        )
        .unwrap();
    let changed = f.session(&queued.id);

    assert_eq!(
        prepared.claim.claim(&f.store),
        Err(CHANGED_UNDER_CONVERSION.to_string())
    );
    assert_eq!(snapshot(&f.session(&queued.id)), snapshot(&changed));
    assert_eq!(f.implementing(), 0);
}

// ── Against the drain ───────────────────────────────────────────────────────

/// The drain and the conversion want the same row. Whichever is first has
/// it, as the kind of session it took it as.
#[test]
fn the_drain_and_a_conversion_do_not_both_take_the_row() {
    // The conversion first: the drain finds nothing to start.
    let f = fixture();
    let queued = f.queued_commit();
    assert_eq!(f.convert(&queued.id), Ok(QueuedSessionStart::Started));
    assert_eq!(f.drain(), Vec::<String>::new());
    let row = f.session(&queued.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    assert_eq!(f.implementing(), 1);

    // The drain first: the session runs as the serial one it was queued as.
    let f = fixture();
    let queued = f.queued_commit();
    assert_eq!(f.drain(), id_list(&[&queued]));
    assert_eq!(f.convert(&queued.id), Err(ALREADY_STARTED.to_string()));
    let row = f.session(&queued.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, None);
    assert_eq!(f.implementing(), 0);
}

/// A conversion and the drain's claim of a queued implementation ask for
/// the same slot. Whichever is first has it, and the other is held.
#[test]
fn a_conversion_and_the_drain_do_not_both_take_the_last_slot() {
    let last_slot = || {
        let f = fixture();
        // Held on the queue by this: the drain's serial pass starts nothing.
        f.serial_commit(SessionStatus::Running);
        let serial = f.queued_commit();
        for _ in 1..INDEPENDENT_IMPLEMENT_CAP {
            f.independent(SessionStatus::Running);
        }
        let implementation = f.independent(SessionStatus::Queued);
        (f, serial, implementation)
    };

    // The conversion first.
    let (f, serial, implementation) = last_slot();
    assert_eq!(f.convert(&serial.id), Ok(QueuedSessionStart::Started));
    assert_eq!(f.drain(), Vec::<String>::new());
    assert_eq!(
        f.session(&implementation.id).status,
        SessionStatus::Queued,
        "the queued implementation waits for a slot"
    );
    assert_eq!(f.implementing(), INDEPENDENT_IMPLEMENT_CAP);

    // The drain first.
    let (f, serial, implementation) = last_slot();
    assert_eq!(f.drain(), id_list(&[&implementation]));
    assert_eq!(
        f.convert(&serial.id),
        Err(independent_implement_cap_message())
    );
    assert_eq!(snapshot(&f.session(&serial.id)), snapshot(&serial));
    assert_eq!(f.implementing(), INDEPENDENT_IMPLEMENT_CAP);
}

/// Conversions that arrive together are held to the cap between them: the
/// slot check and the write are one step under the branch's launch lock.
/// Every one of them passed its first look, when the slots were all free.
#[test]
fn conversions_at_once_are_held_to_the_cap_between_them() {
    let f = fixture();
    f.serial_commit(SessionStatus::Running);
    let queued: Vec<_> = (0..INDEPENDENT_IMPLEMENT_CAP * 3)
        .map(|_| f.queued_commit())
        .collect();
    let claims: Vec<_> = queued
        .iter()
        .map(|session| f.prepare(&session.id).unwrap().claim)
        .collect();
    let barrier = Barrier::new(claims.len());

    let outcomes: Vec<Result<QueuedSessionStart, String>> = std::thread::scope(|scope| {
        let conversions: Vec<_> = claims
            .iter()
            .map(|claim| {
                let (store, barrier) = (&f.store, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    claim.claim(store)
                })
            })
            .collect();
        conversions
            .into_iter()
            .map(|conversion| conversion.join().unwrap())
            .collect()
    });

    let started = outcomes
        .iter()
        .filter(|o| **o == Ok(QueuedSessionStart::Started))
        .count();
    let refused = outcomes
        .iter()
        .filter(|o| **o == Err(independent_implement_cap_message()))
        .count();
    assert_eq!(started, INDEPENDENT_IMPLEMENT_CAP, "{outcomes:?}");
    assert_eq!(refused, queued.len() - INDEPENDENT_IMPLEMENT_CAP);
    assert_eq!(f.implementing(), INDEPENDENT_IMPLEMENT_CAP);
    // The ones that were refused are serial sessions on the queue, as they
    // were.
    for (session, outcome) in queued.iter().zip(&outcomes) {
        if outcome.is_err() {
            assert_eq!(snapshot(&f.session(&session.id)), snapshot(session));
        }
    }
}

/// The drain and a conversion racing for one row: exactly one of them has
/// it, every time, and the loser is told what happened. The drain's claim
/// here is the one the real drain makes, under the branch's launch lock
/// like the conversion's, so the loser finds the row as the winner left it.
#[test]
fn the_drain_and_a_conversion_racing_for_one_row_have_one_winner() {
    for _ in 0..40 {
        let f = fixture();
        let queued = f.queued_commit();
        let conversion = f.prepare(&queued.id).unwrap().claim;
        let drain = QueuedSessionClaim::new(
            &f.branch.id,
            &queued.id,
            BranchSessionScheduleKind::Commit,
            QueuedSessionStartMode::Drain,
        );
        let barrier = Barrier::new(2);
        let store = &f.store;

        let (conversion, drain) = std::thread::scope(|scope| {
            let conversion = scope.spawn(|| {
                barrier.wait();
                conversion.claim(store)
            });
            let drain = scope.spawn(|| {
                barrier.wait();
                drain.claim(store)
            });
            (conversion.join().unwrap(), drain.join().unwrap())
        });

        let row = f.session(&queued.id);
        assert_eq!(row.status, SessionStatus::Running);
        match conversion {
            Ok(start) => {
                assert_eq!(start, QueuedSessionStart::Started);
                assert_eq!(drain, Ok(QueuedSessionStart::Skipped));
                assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
                assert_eq!(f.implementing(), 1);
            }
            Err(reason) => {
                assert_eq!(reason, ALREADY_STARTED);
                assert_eq!(drain, Ok(QueuedSessionStart::Started));
                assert_eq!(row.independent_phase, None);
                assert_eq!(f.implementing(), 0);
            }
        }
    }
}

/// A write that does not hold the launch lock can still land between the
/// conversion's checks and its write. The write is a compare-and-set on the
/// row, so one of the two has the row and the other is refused: never both.
#[test]
fn a_claim_outside_the_launch_lock_and_a_conversion_have_one_winner() {
    for _ in 0..40 {
        let f = fixture();
        let queued = f.queued_commit();
        let conversion = f.prepare(&queued.id).unwrap().claim;
        let barrier = Barrier::new(2);
        let (store, branch_id) = (&f.store, &f.branch.id);

        let (conversion, unlocked) = std::thread::scope(|scope| {
            let conversion = scope.spawn(|| {
                barrier.wait();
                conversion.claim(store)
            });
            let unlocked = scope.spawn(|| {
                barrier.wait();
                claim_startable_queued_sessions(store, branch_id).unwrap()
            });
            (conversion.join().unwrap(), unlocked.join().unwrap())
        });

        let row = f.session(&queued.id);
        assert_eq!(row.status, SessionStatus::Running);
        match conversion {
            Ok(start) => {
                assert_eq!(start, QueuedSessionStart::Started);
                assert_eq!(unlocked, Vec::<String>::new());
                assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
            }
            Err(reason) => {
                assert!(
                    reason == ALREADY_STARTED || reason == CHANGED_UNDER_CONVERSION,
                    "{reason}"
                );
                assert_eq!(unlocked, id_list(&[&queued]));
                assert_eq!(row.independent_phase, None);
                assert_eq!(f.implementing(), 0);
            }
        }
    }
}

/// A queued commit holds back the rows behind it in the branch's line. Once
/// it is converted it is out of that line, and the drain starts what it was
/// holding.
#[test]
fn a_converted_session_no_longer_holds_the_queue_behind_it() {
    let f = fixture();
    f.note(SessionStatus::Running);
    let commit = f.queued_commit();
    let note = f.note(SessionStatus::Queued);
    assert_eq!(f.drain(), Vec::<String>::new(), "held behind the commit");

    assert_eq!(f.convert(&commit.id), Ok(QueuedSessionStart::Started));

    assert_eq!(f.drain(), id_list(&[&note]));
}

// ── What the agent is told ──────────────────────────────────────────────────

/// The conversion changes where the session runs, not what it was asked.
/// The prompt it was queued with, launch context and all, and a follow-up
/// queued for it are there for the start that follows.
#[test]
fn the_task_and_a_queued_follow_up_survive_the_conversion() {
    let f = fixture();
    f.serial_commit(SessionStatus::Running);
    let prompt = embed_launch_context(
        "make the change",
        Some(&BranchSessionLaunchContext {
            source: "review".to_string(),
            scope: "commit".to_string(),
            commit_sha: "abc123".to_string(),
            review_id: None,
        }),
    )
    .unwrap();
    let queued = f.insert(store::Session::new_queued(&prompt));
    f.link_commit(&queued);
    // The one follow-up a session that has not started can have: a reply
    // sent while its project was being transferred.
    f.store
        .add_queued_session_message_held_for_transfer(
            &queued.id,
            "and update the docs",
            &[],
            Some(&f.branch.id),
        )
        .unwrap();
    let follow_ups = f.store.list_queued_session_messages(&queued.id).unwrap();
    assert_eq!(follow_ups.len(), 1);

    let prepared = f.prepare(&queued.id).unwrap();
    assert_eq!(prepared.session.prompt, prompt);
    assert_eq!(
        prepared.claim.claim(&f.store),
        Ok(QueuedSessionStart::Started)
    );

    assert_eq!(f.session(&queued.id).prompt, prompt);
    assert_eq!(
        format!(
            "{:?}",
            f.store.list_queued_session_messages(&queued.id).unwrap()
        ),
        format!("{follow_ups:?}")
    );
}

// ── The command ─────────────────────────────────────────────────────────────

/// The command is the first look, then the start a queued implementation
/// takes with the converting claim, and nothing else: no second way to
/// start a session, and no write of its own.
#[test]
fn the_command_starts_through_the_queued_implementation_path() {
    let body = function_body(include_str!("../convert.rs"), "async fn convert_and_start(");

    let quitting = body.find("is_quitting(").expect("the quit check");
    let prepare = body.find("prepare_conversion(").expect("the first look");
    let start = body
        .find("independent::start_queued_implementation(")
        .expect("the start");
    let kick = body
        .find("KickSource::ConvertedToIndependent")
        .expect("the kick");
    assert!(quitting < prepare && prepare < start && start < kick);
    assert!(body.contains("prepared.claim,"));
    assert!(body.contains("Some(prepared.provider),"));
    // The first look probes login shells for the installed agents.
    assert!(body.contains("spawn_blocking("));
    assert!(body.contains("independent::first_installed_provider,"));
    for other in [
        "start_session(",
        "start_branch_session",
        "queue_branch_session",
        "store.claim_",
        "store.update_",
        "store.transition_",
    ] {
        assert!(!body.contains(other), "{other}");
    }
}

/// The request future may be dropped at any await, and the conversion
/// claims a row: it runs on a task of its own, as "Start now" does.
#[test]
fn the_command_runs_on_its_own_task() {
    let source = include_str!("../convert.rs");
    let body = function_body(
        source,
        "pub async fn start_queued_session_in_parallel_for_branch(",
    );
    assert!(body.contains("tauri::async_runtime::spawn(convert_and_start("));

    let command = function_body(
        include_str!("../../session_commands.rs"),
        "pub async fn start_queued_session_in_parallel(",
    );
    assert!(command.contains("start_queued_session_in_parallel_for_branch("));
}

/// A converting claim is made under the branch's launch lock, before any
/// of the checks an ordinary claim makes, and returns what the conversion
/// decided: a refusal is the caller's error, not a skipped row.
#[test]
fn a_converting_claim_is_decided_under_the_launch_lock() {
    let body = function_body(
        include_str!("../../session_commands.rs"),
        "pub(crate) fn claim(&self, store: &Store) -> Result<QueuedSessionStart, String> {",
    );
    let lock = body.find("launch_lock.lock()").expect("the launch lock");
    let conversion = body
        .find("convert::claim_conversion(")
        .expect("the conversion");
    let ordinary = body
        .find("is_branch_transferring(")
        .expect("the ordinary claim");
    assert!(lock < conversion && conversion < ordinary);
}

/// It is a command of the app and of the web server.
#[test]
fn the_command_is_registered_for_the_app_and_the_web() {
    assert!(include_str!("../../lib.rs")
        .contains("session_commands::start_queued_session_in_parallel,"));
    let web = include_str!("../../web_server.rs");
    let arm = &web[web
        .find("\"start_queued_session_in_parallel\" =>")
        .expect("the web arm")..];
    let arm = &arm[..arm.find("Ok(Value::Null)").expect("end of the arm")];
    assert!(arm.contains("start_queued_session_in_parallel_for_branch("));
    assert!(arm.contains("detached("));
}
