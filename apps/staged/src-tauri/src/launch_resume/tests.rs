use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tauri::Manager;

use super::plan::{
    action_for, classify_candidate, plan_launch_resume, project_session_resume_prompt,
    CandidateKind, LaunchAction, LaunchCandidate, PROJECT_NEVER_STARTED_REASON,
    PROJECT_SESSION_RESUME_PROMPT, PROJECT_SESSION_WAITING_RESUME_PROMPT, PR_NOT_CREATED_REASON,
    REBASE_CUT_OFF_REASON, REBASE_NOT_STARTED_REASON, SQUASH_CUT_OFF_REASON,
    SQUASH_NOT_STARTED_REASON,
};
use super::run::{run_project_phase, run_repo_phase, wait_until_settled, PhaseOutcome};
use super::{build_recovery, handled_through_from_preferences, AnswerGate, LaunchResumeState};
use crate::session_commands::{
    claim_startable_queued_sessions, queued_start_kind, resume_pre_head_within, ClaimedResume,
    QueuedStartKind,
};
use crate::session_runner::SessionRegistry;
use crate::store::{self, CompletionReason, PipelineKind, Session, SessionStatus, Store};

fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app")
}

/// A project with one local branch that has a worktree, so the resume gate's
/// provisioning check passes and `/tmp` is the working directory.
fn store_with_branch() -> (Arc<Store>, store::Project, store::Branch) {
    let store = Arc::new(Store::in_memory().unwrap());
    let mut project = store::Project::new("owner/widgets");
    project.name = "Widgets".to_string();
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "fix-login", "main");
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&project.id, "/tmp").with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();
    (store, project, branch)
}

fn end_with_app_quit(store: &Store, session_id: &str, status: SessionStatus) {
    assert!(store
        .transition_from_running(session_id, status, None, Some(&CompletionReason::AppQuit))
        .unwrap());
}

/// A commit session on `branch` the quit cancelled while running, created at
/// `created_at`, with or without an ACP conversation to load.
fn interrupted_commit(
    store: &Store,
    branch_id: &str,
    created_at: i64,
    agent_id: Option<&str>,
) -> Session {
    let mut session = Session::new_running("commit", Path::new("/tmp")).with_branch(branch_id);
    session.created_at = created_at;
    if let Some(agent_id) = agent_id {
        session = session.with_agent(agent_id);
    }
    store.create_session(&session).unwrap();
    let commit = store::Commit::new_pending(branch_id).with_session(&session.id);
    store.create_commit(&commit).unwrap();
    end_with_app_quit(store, &session.id, SessionStatus::Cancelled);
    session
}

/// A commit session the quit sweep cancelled while it was still queued: no
/// agent, no working dir, bare instructions.
fn interrupted_queued_commit(store: &Store, branch_id: &str, created_at: i64) -> Session {
    let mut session = Session::new_queued("commit").with_branch(branch_id);
    session.created_at = created_at;
    store.create_session(&session).unwrap();
    let commit = store::Commit::new_pending(branch_id).with_session(&session.id);
    store.create_commit(&commit).unwrap();
    assert!(store
        .transition_from_queued(
            &session.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::AppQuit),
        )
        .unwrap());
    session
}

/// A rebase pipeline on `branch` the quit cut off while its agent was
/// resolving conflicts: linked through a pending commit like a commit
/// session, with the ACP conversation the hand-off started.
fn interrupted_rebase(store: &Store, branch_id: &str, created_at: i64, agent_id: &str) -> Session {
    let mut session = Session::new_running("Rebase onto main", Path::new("/tmp"))
        .with_branch(branch_id)
        .with_agent(agent_id);
    session.created_at = created_at;
    session.pipeline =
        Some(store::PipelineExecution::from_steps(&[]).with_kind(store::PipelineKind::Rebase));
    store.create_session(&session).unwrap();
    let commit = store::Commit::new_pending(branch_id).with_session(&session.id);
    store.create_commit(&commit).unwrap();
    end_with_app_quit(store, &session.id, SessionStatus::Error);
    session
}

/// How far a conversation-less pipeline row had got when the quit ended it.
#[derive(Clone, Copy)]
enum CutOff {
    /// Still queued, or refused at the start: no step began.
    BeforeAnyStep,
    /// The quit cancelled it during its second step, as the runner records
    /// that: the step and the ones after it `skipped`, `started_at` kept.
    MidStep,
    /// The process died during its second step: the step still reads
    /// `running`, and dead-owner recovery ended the row.
    Crashed,
}

/// A pipeline row with no conversation that the quit ended, with three
/// command steps. `kind` is `None` for the create-PR pipeline. Rebase and
/// squash get the pending commit they are created with unless
/// `pending_commit` is false, which is what the runner leaves behind when a
/// pipeline ends without its agent (`resolve_pipeline_artifacts_without_ai`).
fn interrupted_pipeline(
    store: &Store,
    branch_id: &str,
    kind: Option<PipelineKind>,
    cut_off: CutOff,
    pending_commit: bool,
) -> Session {
    let step = |label: &str| store::PipelineStep::Command {
        label: label.to_string(),
        command: "true".to_string(),
        on_failure: store::FailureStrategy::Continue,
    };
    let mut pipeline =
        store::PipelineExecution::from_steps(&[step("first"), step("second"), step("third")]);
    pipeline.kind = kind.clone();
    match cut_off {
        CutOff::BeforeAnyStep => {}
        CutOff::MidStep | CutOff::Crashed => {
            pipeline.current_step = 1;
            pipeline.steps[0].status = store::StepStatus::Succeeded;
            pipeline.steps[0].started_at = Some(1);
            pipeline.steps[0].completed_at = Some(2);
            pipeline.steps[1].started_at = Some(3);
            if matches!(cut_off, CutOff::MidStep) {
                pipeline.steps[1].status = store::StepStatus::Skipped;
                pipeline.steps[1].error = Some("Cancelled by user".to_string());
                pipeline.steps[1].completed_at = Some(4);
                pipeline.steps[2].status = store::StepStatus::Skipped;
            } else {
                pipeline.steps[1].status = store::StepStatus::Running;
            }
        }
    }

    let mut session = Session::new_running("pipeline", Path::new("/tmp")).with_branch(branch_id);
    session.pipeline = Some(pipeline);
    store.create_session(&session).unwrap();
    let commit_pipeline = matches!(kind, Some(PipelineKind::Rebase | PipelineKind::Squash));
    if commit_pipeline && pending_commit {
        let commit = store::Commit::new_pending(branch_id).with_session(&session.id);
        store.create_commit(&commit).unwrap();
    }
    let status = if matches!(cut_off, CutOff::Crashed) {
        SessionStatus::Error
    } else {
        SessionStatus::Cancelled
    };
    end_with_app_quit(store, &session.id, status);
    store.get_session(&session.id).unwrap().unwrap()
}

fn interrupted_project_session(
    store: &Store,
    project_id: &str,
    created_at: i64,
    agent_id: Option<&str>,
) -> Session {
    let mut session = Session::new_running("plan", Path::new("/tmp"));
    session.created_at = created_at;
    if let Some(agent_id) = agent_id {
        session = session.with_agent(agent_id);
    }
    store.create_session(&session).unwrap();
    let note = store::ProjectNote::new(project_id, "Plan", "").with_session(&session.id);
    store.create_project_note(&note).unwrap();
    end_with_app_quit(store, &session.id, SessionStatus::Cancelled);
    session
}

fn status_of(store: &Store, session_id: &str) -> SessionStatus {
    store.get_session(session_id).unwrap().unwrap().status
}

fn complete(store: &Store, session_id: &str) {
    assert!(store
        .transition_from_running(
            session_id,
            SessionStatus::Completed,
            None,
            Some(&CompletionReason::TurnComplete),
        )
        .unwrap());
}

fn candidate(
    id: &str,
    branch: Option<&str>,
    created_at: i64,
    kind: CandidateKind,
    agent: bool,
) -> LaunchCandidate {
    LaunchCandidate {
        session_id: id.to_string(),
        branch_id: branch.map(str::to_string),
        created_at,
        kind,
        agent_resumable: agent,
        restart_blocked: None,
        independent_phase: None,
    }
}

const REPO: CandidateKind = CandidateKind::Repo;

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

#[test]
fn action_depends_on_kind_and_conversation() {
    assert_eq!(
        action_for(&candidate("a", Some("b"), 1, REPO, true)),
        LaunchAction::Resume
    );
    assert_eq!(
        action_for(&candidate("a", Some("b"), 1, REPO, false)),
        LaunchAction::Requeue
    );
    assert_eq!(
        action_for(&candidate("a", None, 1, CandidateKind::Project, true)),
        LaunchAction::Resume
    );
    assert_eq!(
        action_for(&candidate("a", None, 1, CandidateKind::Project, false)),
        LaunchAction::Skip {
            reason: PROJECT_NEVER_STARTED_REASON
        }
    );
    assert!(matches!(
        action_for(&candidate("a", None, 1, CandidateKind::Internal, true)),
        LaunchAction::Skip { .. }
    ));

    // A row that may not be restarted is left alone, unless it has a
    // conversation: resuming a turn runs no pipeline step again.
    let blocked = |agent| LaunchCandidate {
        restart_blocked: Some(REBASE_CUT_OFF_REASON),
        ..candidate("a", Some("b"), 1, REPO, agent)
    };
    assert_eq!(
        action_for(&blocked(false)),
        LaunchAction::Skip {
            reason: REBASE_CUT_OFF_REASON
        }
    );
    assert_eq!(action_for(&blocked(true)), LaunchAction::Resume);
}

/// The action for one conversation-less pipeline row, as the plan decides it
/// from the store.
fn pipeline_action(
    kind: Option<PipelineKind>,
    cut_off: CutOff,
    pending_commit: bool,
) -> LaunchAction {
    let (store, _project, branch) = store_with_branch();
    let session = interrupted_pipeline(&store, &branch.id, kind, cut_off, pending_commit);
    let candidate = classify_candidate(&store, &session);
    assert_eq!(candidate.kind, REPO);
    assert!(!candidate.agent_resumable);
    action_for(&candidate)
}

fn skip(reason: &'static str) -> LaunchAction {
    LaunchAction::Skip { reason }
}

/// A rebase or squash that had begun a step is never run again from the
/// start, whether the quit cancelled it (which also deletes its pending
/// commit) or the process died under it (which leaves the commit).
#[test]
fn a_rebase_or_squash_cut_off_mid_run_is_left_for_the_user() {
    for (kind, reason) in [
        (PipelineKind::Rebase, REBASE_CUT_OFF_REASON),
        (PipelineKind::Squash, SQUASH_CUT_OFF_REASON),
    ] {
        assert_eq!(
            pipeline_action(Some(kind.clone()), CutOff::MidStep, false),
            skip(reason)
        );
        assert_eq!(
            pipeline_action(Some(kind.clone()), CutOff::Crashed, true),
            skip(reason)
        );
        // The advice is about the operation itself, not the old pipeline
        // catch-all ("run the push or PR again").
        assert!(reason.contains("git status"), "{reason}");
        assert!(
            !reason.contains("push") && !reason.contains("PR"),
            "{reason}"
        );
    }
}

/// A rebase or squash the quit caught while it was still queued never ran a
/// step and still has its pending commit: it goes back on the queue like any
/// other queued row. Without the commit the branch queue could not schedule
/// it, so it is left with advice to run it again.
#[test]
fn a_rebase_or_squash_that_never_ran_restarts_only_while_it_has_its_commit() {
    for (kind, reason) in [
        (PipelineKind::Rebase, REBASE_NOT_STARTED_REASON),
        (PipelineKind::Squash, SQUASH_NOT_STARTED_REASON),
    ] {
        assert_eq!(
            pipeline_action(Some(kind.clone()), CutOff::BeforeAnyStep, true),
            LaunchAction::Requeue
        );
        assert_eq!(
            pipeline_action(Some(kind), CutOff::BeforeAnyStep, false),
            skip(reason)
        );
    }
}

/// Push and pull run again from the start wherever the quit landed: both are
/// safe to repeat, and neither is scheduled through an artifact.
#[test]
fn a_push_or_pull_restarts_wherever_it_was_cut_off() {
    for kind in [PipelineKind::Push, PipelineKind::Pull] {
        for cut_off in [CutOff::BeforeAnyStep, CutOff::MidStep, CutOff::Crashed] {
            assert_eq!(
                pipeline_action(Some(kind.clone()), cut_off, false),
                LaunchAction::Requeue
            );
        }
    }
}

/// The create-PR pipeline has no kind and no queued form.
#[test]
fn a_pr_pipeline_without_a_conversation_is_left_for_the_user() {
    for cut_off in [CutOff::BeforeAnyStep, CutOff::MidStep, CutOff::Crashed] {
        assert_eq!(
            pipeline_action(None, cut_off, false),
            skip(PR_NOT_CREATED_REASON)
        );
    }
}

/// Why the plan above does not re-queue those rows: the drain schedules a
/// rebase or squash by its pending commit and has no schedule for a
/// kind-less pipeline, so a re-queued one is stepped over on every pass and
/// stays `queued`. A push or pull is scheduled by the row's own branch.
#[test]
fn the_drain_never_starts_a_requeued_pipeline_row_it_cannot_schedule() {
    let (store, _project, branch) = store_with_branch();
    let rebase = interrupted_pipeline(
        &store,
        &branch.id,
        Some(PipelineKind::Rebase),
        CutOff::MidStep,
        false,
    );
    let pr = interrupted_pipeline(&store, &branch.id, None, CutOff::MidStep, false);
    for stranded in [&rebase, &pr] {
        assert!(store.transition_app_quit_to_queued(&stranded.id).unwrap());
    }
    assert!(claim_startable_queued_sessions(&store, &branch.id)
        .unwrap()
        .is_empty());
    for stranded in [&rebase, &pr] {
        assert_eq!(status_of(&store, &stranded.id), SessionStatus::Queued);
    }

    let push = interrupted_pipeline(
        &store,
        &branch.id,
        Some(PipelineKind::Push),
        CutOff::MidStep,
        false,
    );
    assert!(store.transition_app_quit_to_queued(&push.id).unwrap());
    assert_eq!(
        queued_start_kind(&store.get_session(&push.id).unwrap().unwrap()),
        QueuedStartKind::Fresh
    );
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![push.id.clone()]
    );
}

/// Both texts a resumed project session can get.
const PROJECT_RESUME_PROMPTS: [&str; 2] = [
    PROJECT_SESSION_RESUME_PROMPT,
    PROJECT_SESSION_WAITING_RESUME_PROMPT,
];

/// A resumed project session may continue an `app_quit` repo session only
/// toward that session's own goal, never to hand it the next piece of work.
#[test]
fn project_resume_prompt_scopes_continue_to_the_sessions_own_goal() {
    for prompt in PROJECT_RESUME_PROMPTS {
        assert!(prompt
            .contains("with `continue_repo_session` to finish its own goal, or started again"));
    }
}

/// A resumed project session is pointed at the wake-up for sessions that
/// will not end soon.
#[test]
fn project_resume_prompt_sends_long_waits_to_the_wake_up_tool() {
    for prompt in PROJECT_RESUME_PROMPTS {
        assert!(
            prompt.contains("check any handle you were waiting on with `wait_for_repo_session`")
        );
        assert!(prompt.contains(
            "call `wake_when_repo_sessions_end` with their handles and end your turn instead of \
             waiting in a loop"
        ));
        assert!(!prompt.contains("call `wait_for_repo_session` again"));
    }
}

/// What a resumed project session is told about a wake-up it asked for
/// earlier is what the store says, not an assumption. The turn the quit
/// interrupted may be the one a wake-up started, and that wake-up was removed
/// when it was delivered: told that it "is still in place", the session
/// could end its turn with nothing armed.
#[test]
fn project_resume_prompt_says_whether_a_wake_up_is_still_armed() {
    let (store, _project, branch) = store_with_branch();
    let parent = Session::new_running("Coordinate the work", Path::new("/tmp"));
    store.create_session(&parent).unwrap();
    let child = Session::new_running("Do the work", Path::new("/tmp"))
        .with_branch(&branch.id)
        .with_parent_session(&parent.id);
    store.create_session(&child).unwrap();

    // Nothing armed: the woken turn itself was interrupted, or the session
    // never asked.
    let unarmed = project_session_resume_prompt(&store, &parent.id);
    assert_eq!(unarmed, PROJECT_SESSION_RESUME_PROMPT);
    assert!(unarmed.contains("No wake-up is in place for this session now"));
    assert!(unarmed.contains("ask again before you end your turn"));
    assert!(!unarmed.contains("is still in place"));

    // Armed in the interrupted turn: it survived the quit.
    let wakeup = store::SessionWakeup {
        session_id: parent.id.clone(),
        mode: store::WakeupMode::All,
        targets: vec![store::WakeupTarget {
            session_id: child.id.clone(),
            artifact_kind: store::WakeupArtifactKind::Note,
            artifact_id: "note".to_string(),
        }],
        check_in_at: None,
        created_at: 1_000,
    };
    assert!(
        store
            .arm_session_wakeup_unless(&wakeup, |_| Ok(false))
            .unwrap()
            .armed
    );
    let armed = project_session_resume_prompt(&store, &parent.id);
    assert_eq!(armed, PROJECT_SESSION_WAITING_RESUME_PROMPT);
    assert!(armed.contains("The wake-up you asked for before Staged was closed is still in place"));
    assert!(armed.contains("calling the tool again replaces it"));
    assert!(!armed.contains("No wake-up is in place"));

    // Delivered or removed since: back to the first text.
    assert!(store.delete_session_wakeup(&parent.id).unwrap());
    assert_eq!(
        project_session_resume_prompt(&store, &parent.id),
        PROJECT_SESSION_RESUME_PROMPT
    );
}

/// Repo sessions come first, grouped by branch in `created_at` order; project
/// sessions follow in `created_at` order; internal rows are dropped.
#[test]
fn plan_orders_repo_by_branch_then_created_at_and_project_after() {
    let plan = plan_launch_resume(vec![
        candidate("p2", None, 50, CandidateKind::Project, true),
        candidate("b-late", Some("branch-b"), 40, REPO, false),
        candidate("a-late", Some("branch-a"), 30, REPO, true),
        candidate("pikchr", None, 5, CandidateKind::Internal, true),
        candidate("a-early", Some("branch-a"), 10, REPO, false),
        candidate("p1", None, 20, CandidateKind::Project, false),
        candidate("b-early", Some("branch-b"), 35, REPO, true),
    ]);

    let repo: Vec<(&str, &LaunchAction)> = plan
        .repo
        .iter()
        .map(|p| (p.session_id.as_str(), &p.action))
        .collect();
    assert_eq!(
        repo,
        vec![
            ("a-early", &LaunchAction::Requeue),
            ("a-late", &LaunchAction::Resume),
            ("b-early", &LaunchAction::Resume),
            ("b-late", &LaunchAction::Requeue),
        ]
    );
    let project: Vec<&str> = plan.project.iter().map(|p| p.session_id.as_str()).collect();
    assert_eq!(project, vec!["p1", "p2"]);
    assert_eq!(
        plan.project[0].action,
        LaunchAction::Skip {
            reason: PROJECT_NEVER_STARTED_REASON
        }
    );
    assert_eq!(plan.project[1].action, LaunchAction::Resume);
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

#[test]
fn build_recovery_partitions_labels_and_excludes_internal_rows() {
    let (store, project, branch) = store_with_branch();
    let repo = interrupted_commit(&store, &branch.id, 10, Some("acp-1"));
    let queued = interrupted_queued_commit(&store, &branch.id, 20);
    let project_session = interrupted_project_session(&store, &project.id, 30, Some("acp-2"));
    let project_never_started = interrupted_project_session(&store, &project.id, 40, None);

    // Pipeline rows resume like any other: a push linked by its own branch,
    // and a rebase linked by its pending commit, each labelled by its kind.
    let mut push = Session::new_running("Push the current branch to the remote", Path::new("/tmp"))
        .with_branch(&branch.id)
        .with_agent("acp-3");
    push.created_at = 25;
    push.pipeline =
        Some(store::PipelineExecution::from_steps(&[]).with_kind(store::PipelineKind::Push));
    store.create_session(&push).unwrap();
    end_with_app_quit(&store, &push.id, SessionStatus::Cancelled);
    let rebase = interrupted_rebase(&store, &branch.id, 27, "acp-6");

    // Pipeline rows with no conversation. The rebase was cut off mid-run and
    // is listed with what to do about it; the pull runs again.
    let cut_off_rebase = interrupted_pipeline(
        &store,
        &branch.id,
        Some(PipelineKind::Rebase),
        CutOff::MidStep,
        false,
    );
    let pull = interrupted_pipeline(
        &store,
        &branch.id,
        Some(PipelineKind::Pull),
        CutOff::MidStep,
        false,
    );

    // A Pikchr child: no branch, no project note. Never offered.
    let pikchr = Session::new_running("diagram", Path::new("/tmp")).with_agent("acp-4");
    store.create_session(&pikchr).unwrap();
    end_with_app_quit(&store, &pikchr.id, SessionStatus::Cancelled);

    // Ended for another reason: not offered.
    let stopped = interrupted_commit(&store, &branch.id, 50, Some("acp-5"));
    store.transition_app_quit_to_queued(&stopped.id).unwrap();
    assert!(store.transition_queued_to_running(&stopped.id).unwrap());
    assert!(store
        .transition_from_running(
            &stopped.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap());

    let (recovery, newest) = build_recovery(&store, 0)
        .unwrap()
        .expect("something to offer");

    let repo_ids: Vec<&str> = recovery
        .repo_sessions
        .iter()
        .map(|s| s.session_id.as_str())
        .collect();
    // The two conversation-less pipeline rows were created just now, so they
    // follow the rows with a fixed `created_at`.
    assert_eq!(
        repo_ids[..4],
        [
            repo.id.as_str(),
            queued.id.as_str(),
            push.id.as_str(),
            rebase.id.as_str()
        ]
    );
    assert_eq!(repo_ids.len(), 6);
    let offered = |id: &str| {
        recovery
            .repo_sessions
            .iter()
            .find(|s| s.session_id == id)
            .expect("offered")
    };
    let offered_rebase = offered(&cut_off_rebase.id);
    assert_eq!(offered_rebase.disposition, "manual");
    assert_eq!(offered_rebase.reason, Some(REBASE_CUT_OFF_REASON));
    // Labelled by its kind even with its pending commit gone.
    assert_eq!(offered_rebase.label, "rebase on fix-login");
    let offered_pull = offered(&pull.id);
    assert_eq!(offered_pull.disposition, "restart");
    assert_eq!(offered_pull.reason, None);
    assert_eq!(offered_pull.label, "pull on fix-login");
    assert_eq!(recovery.repo_sessions[0].disposition, "resume");
    assert_eq!(recovery.repo_sessions[0].label, "commit on fix-login");
    assert_eq!(
        recovery.repo_sessions[0].branch_name.as_deref(),
        Some("fix-login")
    );
    assert_eq!(
        recovery.repo_sessions[0].project_name.as_deref(),
        Some("Widgets")
    );
    assert_eq!(recovery.repo_sessions[1].disposition, "restart");
    assert_eq!(recovery.repo_sessions[2].disposition, "resume");
    assert_eq!(recovery.repo_sessions[2].reason, None);
    assert_eq!(recovery.repo_sessions[2].label, "push on fix-login");
    assert_eq!(
        recovery.repo_sessions[2].session_type.as_deref(),
        Some("push")
    );
    assert_eq!(recovery.repo_sessions[3].disposition, "resume");
    assert_eq!(recovery.repo_sessions[3].reason, None);
    assert_eq!(recovery.repo_sessions[3].label, "rebase on fix-login");
    // The busy-state projection still reads the pending commit's type.
    assert_eq!(
        recovery.repo_sessions[3].session_type.as_deref(),
        Some("commit")
    );

    let project_ids: Vec<&str> = recovery
        .project_sessions
        .iter()
        .map(|s| s.session_id.as_str())
        .collect();
    assert_eq!(
        project_ids,
        vec![
            project_session.id.as_str(),
            project_never_started.id.as_str()
        ]
    );
    assert_eq!(recovery.project_sessions[0].disposition, "resume");
    assert_eq!(recovery.project_sessions[0].label, "note on Widgets");
    assert_eq!(recovery.project_sessions[1].disposition, "manual");
    assert_eq!(
        recovery.project_sessions[1].reason,
        Some(PROJECT_NEVER_STARTED_REASON)
    );

    let resumable = recovery.resumable_ids();
    assert!(resumable.contains(&push.id) && resumable.contains(&rebase.id));
    assert!(resumable.contains(&pull.id));
    assert!(!resumable.contains(&project_never_started.id));
    assert!(!resumable.contains(&cut_off_rebase.id));
    assert_eq!(resumable.len(), 6);

    // The marker is the newest row offered; nothing is offered past it.
    let max_updated = recovery
        .repo_sessions
        .iter()
        .chain(recovery.project_sessions.iter())
        .map(|s| s.interrupted_at)
        .max()
        .unwrap();
    assert_eq!(newest, max_updated);
    assert!(build_recovery(&store, newest).unwrap().is_none());
}

#[test]
fn handled_marker_reads_missing_or_malformed_as_zero() {
    assert_eq!(handled_through_from_preferences(&serde_json::json!({})), 0);
    assert_eq!(
        handled_through_from_preferences(
            &serde_json::json!({ "launch-resume-handled-through": "x" })
        ),
        0
    );
    assert_eq!(
        handled_through_from_preferences(
            &serde_json::json!({ "launch-resume-handled-through": 1234 })
        ),
        1234
    );
    assert_eq!(
        handled_through_from_preferences(
            &serde_json::json!({ "launch-resume-handled-through": 1234.0 })
        ),
        1234
    );
}

/// The offer stays until it is answered, so a main-window reload between
/// `load()` and the user's answer asks again and sees the same set. The
/// answer clears it and takes the marker exactly once; a second answer has
/// nothing to record.
#[test]
fn state_holds_the_offer_until_it_is_answered() {
    let app = mock_app();
    app.manage(LaunchResumeState::default());
    let (store, _project, branch) = store_with_branch();
    interrupted_commit(&store, &branch.id, 10, Some("acp-1"));

    super::detect_at_launch(app.handle(), &store);
    let first = super::get_interrupted_sessions(app.state()).expect("an offer");
    let after_reload =
        super::get_interrupted_sessions(app.state()).expect("the offer again after a reload");
    assert_eq!(first, after_reload);

    let state = app.state::<LaunchResumeState>();
    let marker = state.take_handled().expect("the marker, once");
    assert_eq!(marker, first.repo_sessions[0].interrupted_at);
    assert!(super::get_interrupted_sessions(app.state()).is_none());
    assert!(state.take_handled().is_none());
}

fn arm_deferred_push(store: &Store, branch_id: &str) {
    store
        .set_branch_deferred_push(
            branch_id,
            Some(store::DeferredPush {
                force: false,
                no_verify: false,
                requested_at: 1,
            }),
        )
        .unwrap();
}

/// The startup pass over armed deferred pushes skips a branch the offer may
/// put work back on — one with an interrupted session of its own, or in a
/// project with an interrupted project session — and kicks the rest. The
/// held branches are kicked when the offer is answered, whichever way.
#[test]
fn launch_holds_deferred_pushes_the_offer_names_and_kicks_the_rest() {
    let (store, project, branch) = store_with_branch();
    let sibling = store::Branch::new(&project.id, "sibling", "main");
    store.create_branch(&sibling).unwrap();
    let other_project = store::Project::new("other/repo");
    store.create_project(&other_project).unwrap();
    let elsewhere = store::Branch::new(&other_project.id, "elsewhere", "main");
    store.create_branch(&elsewhere).unwrap();
    for id in [&branch.id, &sibling.id, &elsewhere.id] {
        arm_deferred_push(&store, id);
    }
    interrupted_commit(&store, &branch.id, 10, Some("acp-1"));

    let kicker = Arc::new(crate::session_queue::BranchQueueKicker::recording());
    let app = mock_app();
    app.manage(Arc::clone(&kicker));
    app.manage(LaunchResumeState::default());
    super::detect_at_launch(app.handle(), &store);
    super::kick_deferred_pushes_at_launch(app.handle(), &store);

    // Only the interrupted commit's own branch waits; its sibling is free.
    let mut kicked = kicker.kicked_branches();
    kicked.sort();
    let mut expected = vec![sibling.id.clone(), elsewhere.id.clone()];
    expected.sort();
    assert_eq!(kicked, expected);
    let state = app.state::<LaunchResumeState>();
    assert_eq!(state.deferred_push_holds(), vec![branch.id.clone()]);
    assert_eq!(state.take_deferred_push_holds(), vec![branch.id.clone()]);
    assert!(state.take_deferred_push_holds().is_empty());

    // An interrupted project session holds every armed branch of its project.
    let (store, project, branch) = store_with_branch();
    let sibling = store::Branch::new(&project.id, "sibling", "main");
    store.create_branch(&sibling).unwrap();
    let other_project = store::Project::new("other/repo");
    store.create_project(&other_project).unwrap();
    let elsewhere = store::Branch::new(&other_project.id, "elsewhere", "main");
    store.create_branch(&elsewhere).unwrap();
    for id in [&branch.id, &sibling.id, &elsewhere.id] {
        arm_deferred_push(&store, id);
    }
    interrupted_project_session(&store, &project.id, 10, Some("acp-2"));

    let kicker = Arc::new(crate::session_queue::BranchQueueKicker::recording());
    let app = mock_app();
    app.manage(Arc::clone(&kicker));
    app.manage(LaunchResumeState::default());
    super::detect_at_launch(app.handle(), &store);
    super::kick_deferred_pushes_at_launch(app.handle(), &store);

    assert_eq!(kicker.kicked_branches(), vec![elsewhere.id.clone()]);
    let mut held = app.state::<LaunchResumeState>().deferred_push_holds();
    held.sort();
    let mut expected = vec![branch.id.clone(), sibling.id.clone()];
    expected.sort();
    assert_eq!(held, expected);
}

/// An interrupted pipeline row holds its branch's deferred push like any
/// other row the offer names: the push waits until the resumed rebase is back
/// in place, so it goes out after the rebase rather than before it finishes.
#[test]
fn launch_holds_the_deferred_push_of_a_branch_with_an_interrupted_pipeline() {
    let (store, project, branch) = store_with_branch();
    let sibling = store::Branch::new(&project.id, "sibling", "main");
    store.create_branch(&sibling).unwrap();
    for id in [&branch.id, &sibling.id] {
        arm_deferred_push(&store, id);
    }
    interrupted_rebase(&store, &branch.id, 10, "acp-1");

    let kicker = Arc::new(crate::session_queue::BranchQueueKicker::recording());
    let app = mock_app();
    app.manage(Arc::clone(&kicker));
    app.manage(LaunchResumeState::default());
    super::detect_at_launch(app.handle(), &store);
    super::kick_deferred_pushes_at_launch(app.handle(), &store);

    let offer = super::get_interrupted_sessions(app.state()).expect("an offer");
    assert_eq!(offer.repo_sessions[0].disposition, "resume");
    assert_eq!(kicker.kicked_branches(), vec![sibling.id.clone()]);
    assert_eq!(
        app.state::<LaunchResumeState>().deferred_push_holds(),
        vec![branch.id.clone()]
    );
}

/// With nothing interrupted there is no offer to wait on: every armed branch
/// is kicked at startup and nothing is held.
#[test]
fn launch_kicks_every_deferred_push_when_nothing_was_interrupted() {
    let (store, _project, branch) = store_with_branch();
    arm_deferred_push(&store, &branch.id);

    let kicker = Arc::new(crate::session_queue::BranchQueueKicker::recording());
    let app = mock_app();
    app.manage(Arc::clone(&kicker));
    app.manage(LaunchResumeState::default());
    super::detect_at_launch(app.handle(), &store);
    super::kick_deferred_pushes_at_launch(app.handle(), &store);

    assert_eq!(
        kicker.kicked(),
        vec![(branch.id.clone(), crate::session_queue::KickSource::Startup)]
    );
    assert!(app
        .state::<LaunchResumeState>()
        .deferred_push_holds()
        .is_empty());
}

/// A launch with nothing interrupted offers nothing and has no marker.
#[test]
fn state_is_empty_when_nothing_was_interrupted() {
    let app = mock_app();
    app.manage(LaunchResumeState::default());
    let (store, _project, _branch) = store_with_branch();

    super::detect_at_launch(app.handle(), &store);
    assert!(super::get_interrupted_sessions(app.state()).is_none());
    assert!(app.state::<LaunchResumeState>().take_handled().is_none());
}

// ---------------------------------------------------------------------------
// Phase 1 ordering
// ---------------------------------------------------------------------------

async fn no_op_resume(_claim: ClaimedResume) -> Result<(), String> {
    Ok(())
}

/// Three rows the quit sweep cancelled while queued, behind a session with a
/// conversation to resume: the resumable one is claimed `running`, the three
/// go back on the queue in their original order, and the drain starts them in
/// that order once the running one finishes.
#[tokio::test]
async fn requeued_rows_drain_in_original_order_behind_a_resumed_session() {
    let (store, _project, branch) = store_with_branch();
    let registry = Arc::new(SessionRegistry::new());
    let app = mock_app();

    let resumable = interrupted_commit(&store, &branch.id, 100, Some("acp-1"));
    let first = interrupted_queued_commit(&store, &branch.id, 200);
    let second = interrupted_queued_commit(&store, &branch.id, 300);
    let third = interrupted_queued_commit(&store, &branch.id, 400);

    // Offered newest-first on purpose: the plan sorts.
    let candidates: Vec<LaunchCandidate> = [&third, &first, &resumable, &second]
        .iter()
        .map(|s| {
            super::plan::classify_candidate(
                &store,
                store.get_session(&s.id).unwrap().as_ref().unwrap(),
            )
        })
        .collect();
    let plan = plan_launch_resume(candidates);
    let order: Vec<&str> = plan.repo.iter().map(|p| p.session_id.as_str()).collect();
    assert_eq!(order, vec![&resumable.id, &first.id, &second.id, &third.id]);

    let outcome = run_repo_phase(&store, &registry, app.handle(), &plan.repo, no_op_resume).await;
    assert_eq!(outcome.resumed, vec![resumable.id.clone()]);
    assert_eq!(
        outcome.requeued,
        vec![first.id.clone(), second.id.clone(), third.id.clone()]
    );
    assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);

    assert_eq!(status_of(&store, &resumable.id), SessionStatus::Running);
    let queued: Vec<String> = store
        .get_queued_sessions_for_branch(&branch.id)
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(
        queued,
        vec![first.id.clone(), second.id.clone(), third.id.clone()]
    );
    for id in [&first.id, &second.id, &third.id] {
        let row = store.get_session(id).unwrap().unwrap();
        assert_eq!(row.completion_reason, None);
        assert_eq!(row.owner_pid, None);
    }

    // The drain: nothing starts while the resumed commit runs, then one at a
    // time in enqueue order.
    assert!(claim_startable_queued_sessions(&store, &branch.id)
        .unwrap()
        .is_empty());
    complete(&store, &resumable.id);
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![first.id.clone()]
    );
    complete(&store, &first.id);
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![second.id.clone()]
    );
    complete(&store, &second.id);
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![third.id.clone()]
    );
}

/// A resumable session created *between* cancelled-at-quit rows is blocked
/// by the row re-queued ahead of it and falls back to the queue itself, so
/// the branch drains in the original order rather than jumping it ahead.
#[tokio::test]
async fn resumable_session_behind_requeued_rows_keeps_its_place() {
    let (store, _project, branch) = store_with_branch();
    let registry = Arc::new(SessionRegistry::new());
    let app = mock_app();

    let first = interrupted_queued_commit(&store, &branch.id, 100);
    let resumable = interrupted_commit(&store, &branch.id, 200, Some("acp-1"));
    let second = interrupted_queued_commit(&store, &branch.id, 300);
    let third = interrupted_queued_commit(&store, &branch.id, 400);

    let candidates: Vec<LaunchCandidate> = [&first, &resumable, &second, &third]
        .iter()
        .map(|s| {
            super::plan::classify_candidate(
                &store,
                store.get_session(&s.id).unwrap().as_ref().unwrap(),
            )
        })
        .collect();
    let plan = plan_launch_resume(candidates);

    let outcome = run_repo_phase(&store, &registry, app.handle(), &plan.repo, no_op_resume).await;
    assert!(outcome.resumed.is_empty());
    assert_eq!(
        outcome.requeued,
        vec![
            first.id.clone(),
            resumable.id.clone(),
            second.id.clone(),
            third.id.clone()
        ]
    );

    let queued: Vec<String> = store
        .get_queued_sessions_for_branch(&branch.id)
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(
        queued,
        vec![
            first.id.clone(),
            resumable.id.clone(),
            second.id.clone(),
            third.id.clone()
        ]
    );

    // The re-queue keeps the conversation: the row the dialog promised to
    // `resume` is started by the drain as a resume of `acp-1`, not from the
    // original prompt, while the rows that never ran start fresh.
    let requeued = store.get_session(&resumable.id).unwrap().unwrap();
    assert_eq!(requeued.status, SessionStatus::Queued);
    assert_eq!(requeued.agent_id.as_deref(), Some("acp-1"));
    assert_eq!(
        queued_start_kind(&requeued),
        QueuedStartKind::Resume {
            agent_session_id: "acp-1".to_string()
        }
    );
    for id in [&first.id, &second.id, &third.id] {
        let row = store.get_session(id).unwrap().unwrap();
        assert_eq!(queued_start_kind(&row), QueuedStartKind::Fresh);
    }

    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![first.id.clone()]
    );
    complete(&store, &first.id);
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![resumable.id.clone()]
    );
    // The claim is the drain's `transition_queued_to_running`, which leaves
    // the agent id for `load_session`.
    let claimed = store.get_session(&resumable.id).unwrap().unwrap();
    assert_eq!(claimed.status, SessionStatus::Running);
    assert_eq!(claimed.agent_id.as_deref(), Some("acp-1"));
}

/// A resume whose pre-run HEAD read hangs is bounded by `RESUME_HEAD_READ_CAP`
/// inside `prepare_resume`, and the bound degrades rather than fails: the
/// read is dropped, the snapshot is `None` (the commit completion hook has
/// nothing to compare against for this run), and the resume goes ahead. The
/// row stays `running` from the claim with nothing recorded as an error, the
/// claim's liveness hold is released when the resume returns (in production
/// the runner's own hold takes over at `start_session`), and the phase moves
/// on to the sessions after it. The rows re-queued behind it on the same
/// branch wait on it as on any running exclusive session and are claimable in
/// order once it completes.
///
/// `resume_claimed_session_for_store` needs a concrete app runtime (the
/// launch takes the action executors and the Wry handle), so the test resume
/// mirrors the production path on a mock runtime: the same bounded read, the
/// claim dropped on return. It shows the bound degrading and the hold
/// releasing; what guards `resume_claimed_session_for_store` and
/// `prepare_resume` themselves is the source pin
/// `session_commands::tests::resume_preparation_bounds_only_the_head_read`.
#[tokio::test]
async fn a_hanging_head_read_costs_the_snapshot_and_the_resume_goes_ahead() {
    let (store, project, branch) = store_with_branch();
    let other_branch = store::Branch::new(&project.id, "fix-signup", "main");
    store.create_branch(&other_branch).unwrap();
    let workdir = store::Workdir::new(&project.id, "/private/tmp").with_branch(&other_branch.id);
    store.create_workdir(&workdir).unwrap();
    let registry = Arc::new(SessionRegistry::new());
    let app = mock_app();

    let slow = interrupted_commit(&store, &branch.id, 100, Some("acp-slow"));
    let behind_one = interrupted_queued_commit(&store, &branch.id, 200);
    let behind_two = interrupted_queued_commit(&store, &branch.id, 300);
    let elsewhere = interrupted_commit(&store, &other_branch.id, 400, Some("acp-ok"));

    let plan = plan_launch_resume(
        [&slow, &behind_one, &behind_two, &elsewhere]
            .iter()
            .map(|s| {
                super::plan::classify_candidate(
                    &store,
                    store.get_session(&s.id).unwrap().as_ref().unwrap(),
                )
            })
            .collect(),
    );
    // Branches are grouped in id order (unspecified here); within the branch
    // the slow row leads and the re-queued rows follow it.
    let position = |id: &str| plan.repo.iter().position(|p| p.session_id == id).unwrap();
    assert!(position(&slow.id) < position(&behind_one.id));
    assert!(position(&behind_one.id) < position(&behind_two.id));

    const CAP: Duration = Duration::from_millis(100);
    let slow_id = slow.id.clone();
    let registry_for_resume = Arc::clone(&registry);
    // What the slow resume's preparation produced for `pre_head_sha`, so the
    // test can assert the degradation and not only that the phase moved on.
    let snapshot = Arc::new(std::sync::Mutex::new(None::<Option<String>>));
    let snapshot_for_resume = Arc::clone(&snapshot);
    let started = std::time::Instant::now();
    let outcome = run_repo_phase(
        &store,
        &registry,
        app.handle(),
        &plan.repo,
        move |claim: ClaimedResume| {
            let registry = Arc::clone(&registry_for_resume);
            let snapshot = Arc::clone(&snapshot_for_resume);
            let slow = claim.session.id == slow_id;
            async move {
                if !slow {
                    return Ok(());
                }
                // `prepare_resume`'s HEAD read, minus the launch: the read
                // never finishes, the bound drops it, and the preparation
                // carries on with no snapshot. The claim (and with it the
                // hold the bound protects: live here, released on return) is
                // dropped as the production resume drops it, after the runner
                // would have taken the row.
                assert!(registry.is_live(&claim.session.id));
                let pre_head_sha =
                    resume_pre_head_within(CAP, &claim.session.id, std::future::pending()).await;
                *snapshot.lock().unwrap() = Some(pre_head_sha);
                drop(claim);
                Ok(())
            }
        },
    )
    .await;

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the cap, not the hang, ended the wait"
    );
    assert_eq!(*snapshot.lock().unwrap(), Some(None), "no pre-run snapshot");
    let mut resumed = outcome.resumed.clone();
    resumed.sort();
    let mut expected = vec![slow.id.clone(), elsewhere.id.clone()];
    expected.sort();
    assert_eq!(resumed, expected);
    assert_eq!(
        outcome.requeued,
        vec![behind_one.id.clone(), behind_two.id.clone()]
    );
    assert_eq!(outcome.failed, vec![]);

    // The slow row resumed: `running` from the claim, no error recorded, and
    // the claim's hold released now that the resume has returned.
    let resumed_row = store.get_session(&slow.id).unwrap().unwrap();
    assert_eq!(resumed_row.status, SessionStatus::Running);
    assert_eq!(resumed_row.error_message, None);
    assert_eq!(resumed_row.completion_reason, None);
    assert_eq!(resumed_row.agent_id.as_deref(), Some("acp-slow"));
    assert!(!registry.is_live(&slow.id));

    // The re-queued rows behind it wait on the resumed session like any
    // running exclusive session, and are claimable in order once it is done.
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        Vec::<String>::new()
    );
    complete(&store, &slow.id);
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![behind_one.id.clone()]
    );
    complete(&store, &behind_one.id);
    assert_eq!(
        claim_startable_queued_sessions(&store, &branch.id).unwrap(),
        vec![behind_two.id.clone()]
    );

    assert_eq!(status_of(&store, &elsewhere.id), SessionStatus::Running);
}

/// A row that moved before the phase reached it (resumed by hand, or by
/// another instance) is left alone.
#[tokio::test]
async fn phase_skips_rows_that_are_no_longer_interrupted() {
    let (store, _project, branch) = store_with_branch();
    let registry = Arc::new(SessionRegistry::new());
    let app = mock_app();

    let session = interrupted_queued_commit(&store, &branch.id, 100);
    let candidates = vec![super::plan::classify_candidate(
        &store,
        store.get_session(&session.id).unwrap().as_ref().unwrap(),
    )];
    let plan = plan_launch_resume(candidates);

    assert!(store.transition_app_quit_to_queued(&session.id).unwrap());
    assert!(store.transition_queued_to_running(&session.id).unwrap());

    let outcome = run_repo_phase(&store, &registry, app.handle(), &plan.repo, no_op_resume).await;
    assert_eq!(outcome, PhaseOutcome::default());
    assert_eq!(status_of(&store, &session.id), SessionStatus::Running);
}

/// A pipeline row whose agent turn the quit cut off is resumed through the
/// gate like any other row with a conversation: claimed `running` and handed
/// to the resume, which continues the turn rather than rerunning the steps.
#[tokio::test]
async fn phase_resumes_a_pipeline_row_with_a_conversation() {
    let (store, _project, branch) = store_with_branch();
    let registry = Arc::new(SessionRegistry::new());
    let app = mock_app();

    let rebase = interrupted_rebase(&store, &branch.id, 100, "acp-3");

    let plan = plan_launch_resume(vec![super::plan::classify_candidate(
        &store,
        store.get_session(&rebase.id).unwrap().as_ref().unwrap(),
    )]);
    assert_eq!(plan.repo[0].action, LaunchAction::Resume);

    let claimed = std::sync::Mutex::new(Vec::new());
    let outcome = run_repo_phase(&store, &registry, app.handle(), &plan.repo, |claim| {
        claimed.lock().unwrap().push(claim.session.id.clone());
        async { Ok(()) }
    })
    .await;
    assert_eq!(outcome.resumed, vec![rebase.id.clone()]);
    assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    assert_eq!(*claimed.lock().unwrap(), vec![rebase.id.clone()]);
    assert_eq!(status_of(&store, &rebase.id), SessionStatus::Running);
}

/// A pipeline row the gate blocks (a row re-queued ahead of it) waits its turn
/// with its conversation intact, so the drain resumes its agent turn instead
/// of running the pipeline's steps again.
#[tokio::test]
async fn blocked_pipeline_row_is_requeued_to_resume_its_turn() {
    let (store, _project, branch) = store_with_branch();
    let registry = Arc::new(SessionRegistry::new());
    let app = mock_app();

    let first = interrupted_queued_commit(&store, &branch.id, 100);
    let rebase = interrupted_rebase(&store, &branch.id, 200, "acp-3");

    let candidates: Vec<LaunchCandidate> = [&first, &rebase]
        .iter()
        .map(|s| {
            super::plan::classify_candidate(
                &store,
                store.get_session(&s.id).unwrap().as_ref().unwrap(),
            )
        })
        .collect();
    let plan = plan_launch_resume(candidates);
    let outcome = run_repo_phase(&store, &registry, app.handle(), &plan.repo, no_op_resume).await;
    assert!(outcome.resumed.is_empty(), "{:?}", outcome.resumed);
    assert_eq!(outcome.requeued, vec![first.id.clone(), rebase.id.clone()]);

    let requeued = store.get_session(&rebase.id).unwrap().unwrap();
    assert_eq!(requeued.status, SessionStatus::Queued);
    assert_eq!(
        queued_start_kind(&requeued),
        QueuedStartKind::Resume {
            agent_session_id: "acp-3".to_string()
        }
    );
}

// ---------------------------------------------------------------------------
// Settlement and phase 2
// ---------------------------------------------------------------------------

#[tokio::test]
async fn settlement_counts_queued_terminal_and_live_running_rows() {
    let (store, _project, branch) = store_with_branch();
    let registry = Arc::new(SessionRegistry::new());

    let queued = interrupted_queued_commit(&store, &branch.id, 100);
    assert!(store.transition_app_quit_to_queued(&queued.id).unwrap());
    let terminal = interrupted_commit(&store, &branch.id, 200, None);
    let running = interrupted_commit(&store, &branch.id, 300, Some("acp-1"));
    assert!(store.transition_to_running(&running.id).unwrap());

    let ids = vec![queued.id.clone(), terminal.id.clone(), running.id.clone()];
    // Running with nothing in the registry owning it: not settled.
    let pending = wait_until_settled(&store, &registry, &ids, Duration::from_millis(50)).await;
    assert_eq!(pending, vec![running.id.clone()]);

    // A liveness hold is what a claim or a registering runner provides.
    let _hold = registry.hold(&running.id);
    let pending = wait_until_settled(&store, &registry, &ids, Duration::from_millis(50)).await;
    assert!(pending.is_empty());
}

#[tokio::test]
async fn project_phase_resumes_only_sessions_with_a_conversation() {
    let (store, project, _branch) = store_with_branch();
    let registry = Arc::new(SessionRegistry::new());

    let resumable = interrupted_project_session(&store, &project.id, 100, Some("acp-1"));
    let never_started = interrupted_project_session(&store, &project.id, 200, None);

    let plan = plan_launch_resume(
        [&resumable, &never_started]
            .iter()
            .map(|s| {
                super::plan::classify_candidate(
                    &store,
                    store.get_session(&s.id).unwrap().as_ref().unwrap(),
                )
            })
            .collect(),
    );
    assert!(plan.repo.is_empty());

    let outcome = run_project_phase(&store, &registry, &plan.project, |_claim, _prompt| {
        std::future::ready(Ok(()))
    })
    .await;
    assert_eq!(outcome.resumed, vec![resumable.id.clone()]);
    assert_eq!(
        outcome.skipped,
        vec![(
            never_started.id.clone(),
            PROJECT_NEVER_STARTED_REASON.to_string()
        )]
    );
    assert_eq!(status_of(&store, &resumable.id), SessionStatus::Running);
    assert_eq!(
        status_of(&store, &never_started.id),
        SessionStatus::Cancelled
    );
}

/// The phase resumes each project session on the text that is true for it:
/// one with a wake-up armed is told it is still in place, one with none that
/// none is. `project_session_resume_prompt` is tested on its own above; this
/// is the phase using it, for the session it has just claimed. With the
/// plain prompt for every session, the first one here would be told to ask
/// again for a wake-up it still has, and the reverse mistake would let a
/// session end its turn with nothing armed.
#[tokio::test]
async fn project_phase_resumes_each_session_on_the_prompt_that_is_true_for_it() {
    let (store, project, branch) = store_with_branch();
    let registry = Arc::new(SessionRegistry::new());

    let waiting = interrupted_project_session(&store, &project.id, 100, Some("acp-1"));
    let plain = interrupted_project_session(&store, &project.id, 200, Some("acp-2"));
    let child = Session::new_running("Do the work", Path::new("/tmp"))
        .with_branch(&branch.id)
        .with_parent_session(&waiting.id);
    store.create_session(&child).unwrap();
    let wakeup = store::SessionWakeup {
        session_id: waiting.id.clone(),
        mode: store::WakeupMode::All,
        targets: vec![store::WakeupTarget {
            session_id: child.id.clone(),
            artifact_kind: store::WakeupArtifactKind::Note,
            artifact_id: "note".to_string(),
        }],
        check_in_at: None,
        created_at: 1_000,
    };
    assert!(
        store
            .arm_session_wakeup_unless(&wakeup, |_| Ok(false))
            .unwrap()
            .armed
    );

    let plan = plan_launch_resume(
        [&waiting, &plain]
            .iter()
            .map(|s| {
                super::plan::classify_candidate(
                    &store,
                    store.get_session(&s.id).unwrap().as_ref().unwrap(),
                )
            })
            .collect(),
    );
    let resumed_on = std::sync::Mutex::new(Vec::new());
    let outcome = run_project_phase(&store, &registry, &plan.project, |claim, prompt| {
        // Claimed by the time the prompt is chosen: no wake-up can be
        // delivered to the session between the two.
        assert_eq!(status_of(&store, &claim.session.id), SessionStatus::Running);
        resumed_on.lock().unwrap().push((claim.session.id, prompt));
        std::future::ready(Ok(()))
    })
    .await;

    assert_eq!(outcome.resumed, vec![waiting.id.clone(), plain.id.clone()]);
    assert_eq!(
        resumed_on.into_inner().unwrap(),
        vec![
            (waiting.id, PROJECT_SESSION_WAITING_RESUME_PROMPT),
            (plain.id, PROJECT_SESSION_RESUME_PROMPT),
        ]
    );
}

// ---------------------------------------------------------------------------
// The answer gate
// ---------------------------------------------------------------------------

/// Only a branch session the quit ended can be waiting for an answer.
#[test]
fn only_a_quit_ended_branch_session_awaits_an_answer() {
    let (store, _project, branch) = store_with_branch();
    let nothing_answered = AnswerGate::new(0, []);

    let quit_ended = interrupted_commit(&store, &branch.id, 10, Some("acp-1"));
    let row = store.get_session(&quit_ended.id).unwrap().unwrap();
    assert!(nothing_answered.awaits_answer(&row));
    assert!(!AnswerGate::all_answered().awaits_answer(&row));

    // Ended by anything else, the row is what it says.
    let stopped = Session::new_running("commit", Path::new("/tmp")).with_branch(&branch.id);
    store.create_session(&stopped).unwrap();
    assert!(store
        .transition_from_running(
            &stopped.id,
            SessionStatus::Cancelled,
            None,
            Some(&CompletionReason::Interrupted),
        )
        .unwrap());
    let row = store.get_session(&stopped.id).unwrap().unwrap();
    assert!(!nothing_answered.awaits_answer(&row));

    // A quit-ended row off any branch is never offered by its branch.
    let project_session = Session::new_running("project", Path::new("/tmp"));
    store.create_session(&project_session).unwrap();
    end_with_app_quit(&store, &project_session.id, SessionStatus::Cancelled);
    let row = store.get_session(&project_session.id).unwrap().unwrap();
    assert!(!nothing_answered.awaits_answer(&row));
}

/// Answering moves this process's marker whether or not the preferences
/// file could be saved, and the later of the two markers counts.
#[test]
fn answering_the_offer_moves_the_gate_s_marker() {
    let app = mock_app();
    app.manage(LaunchResumeState::default());
    let (store, _project, branch) = store_with_branch();
    let session = interrupted_commit(&store, &branch.id, 10, Some("acp-1"));
    let row = store.get_session(&session.id).unwrap().unwrap();
    let state = app.state::<LaunchResumeState>();

    super::detect_at_launch(app.handle(), &store);
    // The offer is open: the row is newer than anything handled.
    assert!(state.answer_gate(0).awaits_answer(&row));
    // Another Staged process answered an offer that covered the row, and
    // the file says so.
    assert!(!state.answer_gate(row.updated_at).awaits_answer(&row));

    let marker = state.take_handled().expect("the marker");
    assert_eq!(marker, row.updated_at);
    assert!(!state.answer_gate(0).awaits_answer(&row));

    // A row a later quit ends is in the next offer, not this one.
    let mut later = row.clone();
    later.updated_at = marker + 1;
    assert!(state.answer_gate(0).awaits_answer(&later));
}

/// A session an answer is restarting awaits that restart from before the
/// marker moves until the run is over, counted across overlapping answers.
#[test]
fn a_session_being_restarted_awaits_until_the_run_is_over() {
    let (store, _project, branch) = store_with_branch();
    let session = interrupted_commit(&store, &branch.id, 10, Some("acp-1"));
    let row = store.get_session(&session.id).unwrap().unwrap();
    let state = LaunchResumeState::default();
    let ids = vec![session.id.clone()];
    // The marker as an answered offer leaves it.
    let handled = row.updated_at;
    let awaits = || state.answer_gate(handled).awaits_answer(&row);

    assert!(!awaits());
    state.begin_restart(&ids);
    assert!(awaits());
    // A second answer (two windows) names the same session.
    state.begin_restart(&ids);
    state.finish_restart(&ids);
    assert!(awaits());
    state.finish_restart(&ids);
    assert!(!awaits());
    // A run that finishes without having been announced changes nothing.
    state.finish_restart(&ids);
    state.finish_restart(&["never-announced".to_string()]);
    assert!(!awaits());
}
