//! Tests for the wake-up service: the rules ([`evaluate`]), the message
//! ([`message`]), a pass with its deliveries ([`pass`]), the arming API
//! ([`arm`]), a launch after a quit ([`launch`]), and what clients are told
//! with what a run's ending does ([`changed`]), which thread and read lane a
//! pass's store calls are made on ([`threads`]), and what becomes of a
//! delivered wake-up's row and of the turn it started ([`spent`]).
//!
//! No agent runs here. A delivery is everything up to the resume being
//! claimed, with the resume itself a recorder: the claim is the real one
//! (`session_commands::wakeup_resume_gate`), so the row is `running` when
//! the recorder is called, as it is in the app.

mod arm;
mod changed;
mod evaluate;
mod launch;
mod left_armed;
mod message;
mod pass;
mod spent;
mod threads;

use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::launch_resume::AnswerGate;
use crate::session_commands::ClaimedResume;
use crate::session_runner::SessionRegistry;
use crate::store::{
    self, CompletionReason, Session, SessionStatus, SessionWakeup, Store, WakeupArtifactKind,
    WakeupMode, WakeupTarget,
};

use super::arm::{ArmOutcome, WakeupRequest};
use super::pass::{run_pass, PassEnv, PassReport};

/// What stands in for the note-revision guidance in a pass.
const GUIDANCE: &str = "Revise the note and call write_note.";

/// A project with one repo and one local branch whose worktree is `/tmp`,
/// and a project session that has finished its turn: the session that
/// waits.
struct Fixture {
    store: Arc<Store>,
    registry: Arc<SessionRegistry>,
    branch: store::Branch,
    parent: Session,
}

fn fixture() -> Fixture {
    let store = Arc::new(Store::in_memory().unwrap());
    let mut project = store::Project::new("owner/widgets");
    project.name = "Widgets".to_string();
    store.create_project(&project).unwrap();
    let repo = store::ProjectRepo::new(&project.id, "owner/widgets", None).primary();
    store.create_project_repo(&repo, "fix-login").unwrap();
    let branch = store::Branch::new(&project.id, "fix-login", "main").with_project_repo(&repo.id);
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&project.id, "/tmp").with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();

    let parent =
        Session::new_running("Coordinate the work", Path::new("/tmp")).with_agent("acp-parent");
    store.create_session(&parent).unwrap();
    end(
        &store,
        &parent.id,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );

    Fixture {
        store,
        registry: Arc::new(SessionRegistry::new()),
        branch,
        parent,
    }
}

impl Fixture {
    /// A running repo session the parent started, with the artifact its
    /// handle names.
    fn child(&self, kind: WakeupArtifactKind) -> (Session, WakeupTarget) {
        self.child_of(&self.parent.id, kind)
    }

    fn child_of(&self, parent_id: &str, kind: WakeupArtifactKind) -> (Session, WakeupTarget) {
        let session = Session::new_running("Do the work", Path::new("/tmp"))
            .with_agent("acp-child")
            .with_branch(&self.branch.id)
            .with_parent_session(parent_id);
        self.store.create_session(&session).unwrap();
        let artifact_id = match kind {
            WakeupArtifactKind::Note => {
                let note =
                    store::Note::new(&self.branch.id, "Findings", "").with_session(&session.id);
                self.store.create_note(&note).unwrap();
                note.id
            }
            WakeupArtifactKind::Commit => {
                let commit = store::Commit::new_pending(&self.branch.id).with_session(&session.id);
                self.store.create_commit(&commit).unwrap();
                commit.id
            }
            WakeupArtifactKind::Review => {
                let review =
                    store::Review::new(&self.branch.id, "abc123", store::ReviewScope::Commit)
                        .with_session(&session.id);
                self.store.create_review(&review).unwrap();
                review.id
            }
        };
        let target = WakeupTarget {
            session_id: session.id.clone(),
            artifact_kind: kind,
            artifact_id,
        };
        (session, target)
    }

    /// A running note session the parent started.
    fn note_child(&self) -> (Session, WakeupTarget) {
        self.child(WakeupArtifactKind::Note)
    }

    fn complete(&self, session_id: &str) {
        end(
            &self.store,
            session_id,
            SessionStatus::Completed,
            CompletionReason::TurnComplete,
        );
    }

    /// Arm a wake-up for the parent through the service's own API, as the
    /// MCP tool does, with every launch offer answered.
    fn arm(&self, mode: WakeupMode, targets: &[&WakeupTarget]) -> SessionWakeup {
        self.arm_at(mode, targets, store::now_timestamp())
    }

    /// [`Self::arm`] at `now` (ms): in the past, for a wake-up whose default
    /// check-in (four hours on) has fallen due by the real clock.
    fn arm_at(&self, mode: WakeupMode, targets: &[&WakeupTarget], now: i64) -> SessionWakeup {
        let outcome = super::arm::arm(
            &self.store,
            &AnswerGate::all_answered(),
            WakeupRequest {
                session_id: self.parent.id.clone(),
                mode,
                targets: targets.iter().map(|target| (*target).clone()).collect(),
                check_in_after_minutes: None,
            },
            now,
        )
        .unwrap();
        match outcome {
            ArmOutcome::Armed { wakeup, .. } => wakeup,
            other => panic!("expected the wake-up to be armed, got {other:?}"),
        }
    }

    fn armed(&self) -> Option<SessionWakeup> {
        self.store.get_session_wakeup(&self.parent.id).unwrap()
    }

    fn status(&self, session_id: &str) -> SessionStatus {
        self.store.get_session(session_id).unwrap().unwrap().status
    }

    /// When the session last finished (`sessions.finished_at`), if it has.
    fn finished_at(&self, session_id: &str) -> Option<i64> {
        self.store.session_finished_at(session_id)
    }

    /// Put the session's last finish at `at`. The fixture's parent finished
    /// a turn before it armed anything, so it has one; `None` makes it a
    /// session that has only ever ended a turn to wait, and a fixed time far
    /// below the clock shows a later finish as a changed value.
    fn set_finished_at(&self, session_id: &str, at: Option<i64>) {
        let rows = self
            .store
            .hold_connection()
            .execute(
                "UPDATE sessions SET finished_at = ?1 WHERE id = ?2",
                rusqlite::params![at, session_id],
            )
            .unwrap();
        assert_eq!(rows, 1);
    }

    /// A pass now, with every launch offer answered and the app not
    /// quitting.
    async fn pass(&self, resumes: &Resumes) -> PassReport {
        self.pass_with(resumes, store::now_timestamp(), AnswerGate::all_answered())
            .await
    }

    async fn pass_with(&self, resumes: &Resumes, now: i64, gate: AnswerGate) -> PassReport {
        self.pass_launched(resumes, now, 0, gate).await
    }

    /// A pass at `now` during which `in_the_gap` happens to each wake-up
    /// the pass finds due, after it was found due and before its session is
    /// claimed.
    ///
    /// It runs where the pass asks for the note guidance: the row has been
    /// read and decided on and its targets summarized, each a handoff of its
    /// own, and the claim's handoff is next. In the app that stretch is the
    /// pass waiting on the blocking pool and, in the background lane, for a
    /// place among the store's readers.
    async fn pass_with_gap(
        &self,
        resumes: &Resumes,
        now: i64,
        in_the_gap: impl Fn(),
    ) -> PassReport {
        run_pass(
            &self.store,
            &self.registry,
            PassEnv {
                now,
                check_ins_from: 0,
                gate: AnswerGate::all_answered,
                note_guidance: |_: &Session| {
                    in_the_gap();
                    GUIDANCE.to_string()
                },
                quitting: || false,
                left_armed: |_| {},
            },
            resumes.recorder(),
        )
        .await
    }

    /// A pass at `now` in a process whose check-ins are held until
    /// `check_ins_from` (the grace after launch).
    async fn pass_launched(
        &self,
        resumes: &Resumes,
        now: i64,
        check_ins_from: i64,
        gate: AnswerGate,
    ) -> PassReport {
        run_pass(
            &self.store,
            &self.registry,
            PassEnv {
                now,
                check_ins_from,
                gate: move || gate,
                note_guidance: |_: &Session| GUIDANCE.to_string(),
                quitting: || false,
                left_armed: |_| {},
            },
            resumes.recorder(),
        )
        .await
    }
}

/// End a running session with `status` and `reason`.
fn end(store: &Store, session_id: &str, status: SessionStatus, reason: CompletionReason) {
    assert!(store
        .transition_from_running(session_id, status, None, Some(&reason))
        .unwrap());
}

/// The resumes a pass launched: each claimed session with the message it
/// was resumed on.
#[derive(Default)]
struct Resumes {
    launched: Mutex<Vec<(String, String)>>,
}

impl Resumes {
    fn recorder(
        &self,
    ) -> impl Fn(ClaimedResume, String) -> std::future::Ready<Result<(), String>> + '_ {
        move |claim, message| {
            self.launched
                .lock()
                .unwrap()
                .push((claim.session.id.clone(), message));
            std::future::ready(Ok(()))
        }
    }

    fn sessions(&self) -> Vec<String> {
        self.launched
            .lock()
            .unwrap()
            .iter()
            .map(|(session_id, _)| session_id.clone())
            .collect()
    }

    fn messages(&self) -> Vec<String> {
        self.launched
            .lock()
            .unwrap()
            .iter()
            .map(|(_, message)| message.clone())
            .collect()
    }
}

/// A session row in `status`, for the rules that read rows alone.
fn row(status: SessionStatus, reason: Option<CompletionReason>) -> Session {
    let mut session = Session::new_running("work", Path::new("/tmp"));
    session.status = status;
    session.completion_reason = reason;
    session
}

/// A repo session's row the quit ended, last written at `updated_at`.
fn quit_ended_row(status: SessionStatus, updated_at: i64) -> Session {
    let mut session = row(status, Some(CompletionReason::AppQuit));
    session.branch_id = Some("branch".to_string());
    session.updated_at = updated_at;
    session
}
