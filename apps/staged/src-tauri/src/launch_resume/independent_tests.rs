//! Launch resume for independent commit sessions: what the plan decides
//! for each phase, and what the repo phase then does to the row.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::build_recovery;
use super::plan::{
    action_for, classify_candidate, plan_launch_resume, CandidateKind, LaunchAction,
    LaunchCandidate, PlannedSession, INTEGRATED_REASON,
};
use super::run::{run_repo_phase, PhaseOutcome};
use crate::session_commands::ClaimedResume;
use crate::session_runner::SessionRegistry;
use crate::store::{self, CompletionReason, IndependentPhase, Session, SessionStatus, Store};

fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
    tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app")
}

/// A project with one local branch that has a worktree, so the resume
/// gate's provisioning check passes.
fn store_with_branch() -> (Arc<Store>, store::Branch) {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/widgets");
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "fix-login", "main");
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&project.id, "/tmp").with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();
    (store, branch)
}

/// An independent commit session the quit ended in `phase`, with its
/// pending commit. `working_dir` stands for its side worktree. A session
/// that is waiting for the branch was queued when the quit came; in any
/// other phase it was running.
fn interrupted(
    store: &Store,
    branch_id: &str,
    phase: IndependentPhase,
    agent_id: Option<&str>,
    working_dir: &str,
) -> Session {
    let mut session = Session::new_running("parallel", Path::new(working_dir))
        .as_independent()
        .with_branch(branch_id);
    session.independent_phase = Some(phase);
    session.independent_base_sha = Some("b".repeat(40));
    if let Some(agent_id) = agent_id {
        session = session.with_agent(agent_id);
    }
    let waiting = phase == IndependentPhase::AwaitingIntegration;
    if waiting {
        session.status = SessionStatus::Queued;
        session.owner_pid = None;
    }
    store.create_session(&session).unwrap();
    let commit = store::Commit::new_pending(branch_id).with_session(&session.id);
    store.create_commit(&commit).unwrap();

    let reason = Some(&CompletionReason::AppQuit);
    let ended = if waiting {
        store.transition_from_queued(&session.id, SessionStatus::Cancelled, None, reason)
    } else {
        store.transition_from_running(&session.id, SessionStatus::Cancelled, None, reason)
    };
    assert!(ended.unwrap());
    store.get_session(&session.id).unwrap().unwrap()
}

fn row(store: &Store, session_id: &str) -> Session {
    store.get_session(session_id).unwrap().unwrap()
}

fn planned(store: &Store, sessions: &[&Session]) -> Vec<PlannedSession> {
    let candidates = sessions
        .iter()
        .map(|session| classify_candidate(store, &row(store, &session.id)))
        .collect();
    plan_launch_resume(candidates).repo
}

/// Runs the repo phase with a resume that counts its calls.
async fn run(store: &Arc<Store>, plan: &[PlannedSession]) -> (PhaseOutcome, usize) {
    let registry = Arc::new(SessionRegistry::new());
    let app = mock_app();
    let resumes = AtomicUsize::new(0);
    let outcome = run_repo_phase(store, &registry, app.handle(), plan, |_: ClaimedResume| {
        resumes.fetch_add(1, Ordering::SeqCst);
        async { Ok(()) }
    })
    .await;
    (outcome, resumes.load(Ordering::SeqCst))
}

fn candidate(phase: Option<IndependentPhase>, agent: bool) -> LaunchCandidate {
    LaunchCandidate {
        session_id: "a".to_string(),
        branch_id: Some("b".to_string()),
        created_at: 1,
        kind: CandidateKind::Repo,
        agent_resumable: agent,
        restart_blocked: None,
        independent_phase: phase,
    }
}

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

/// The phase decides before the conversation does. A session that is
/// implementing is planned like a serial commit session. One that has
/// implemented and not landed goes back on the queue to land, never
/// resumed in place. One that has landed is left alone.
#[test]
fn the_plan_for_an_independent_session_follows_its_phase() {
    use IndependentPhase::*;

    assert_eq!(
        action_for(&candidate(Some(Implementing), true)),
        LaunchAction::Resume
    );
    assert_eq!(
        action_for(&candidate(Some(Implementing), false)),
        LaunchAction::Requeue
    );
    for phase in [AwaitingIntegration, Integrating] {
        for agent in [true, false] {
            assert_eq!(
                action_for(&candidate(Some(phase), agent)),
                LaunchAction::RequeueToLand
            );
        }
    }
    assert_eq!(
        action_for(&candidate(Some(Integrated), true)),
        LaunchAction::Skip {
            reason: INTEGRATED_REASON
        }
    );
    // A serial session is planned as before.
    assert_eq!(action_for(&candidate(None, true)), LaunchAction::Resume);
    assert_eq!(action_for(&candidate(None, false)), LaunchAction::Requeue);
}

/// Landing continues the conversation the session implemented in, so the
/// dialog lists it as a resume, and a session that has landed as one to
/// look at by hand.
#[test]
fn the_dialog_lists_a_session_that_has_yet_to_land_as_a_resume() {
    assert_eq!(LaunchAction::RequeueToLand.as_str(), "resume");
    assert_eq!(LaunchAction::RequeueToLand.skip_reason(), None);

    let (store, branch) = store_with_branch();
    let integrating = interrupted(
        &store,
        &branch.id,
        IndependentPhase::Integrating,
        Some("acp-1"),
        "/tmp",
    );
    let landed = interrupted(
        &store,
        &branch.id,
        IndependentPhase::Integrated,
        Some("acp-2"),
        "/tmp",
    );
    assert_eq!(
        classify_candidate(&store, &integrating).independent_phase,
        Some(IndependentPhase::Integrating)
    );

    let (recovery, _newest) = build_recovery(&store, 0).unwrap().unwrap();
    let listed = |id: &str| {
        recovery
            .repo_sessions
            .iter()
            .find(|session| session.session_id == id)
            .unwrap_or_else(|| panic!("{id} is listed"))
    };
    assert_eq!(listed(&integrating.id).disposition, "resume");
    assert_eq!(listed(&integrating.id).reason, None);
    assert_eq!(listed(&landed.id).disposition, "manual");
    assert_eq!(listed(&landed.id).reason, Some(INTEGRATED_REASON));
}

// ---------------------------------------------------------------------------
// The repo phase
// ---------------------------------------------------------------------------

/// A session the quit ended while it was landing, or while it waited to,
/// goes back on its branch's queue in the waiting phase, in the place its
/// start time gives it, and is not resumed. A `queued` row in the
/// integrating phase, which nothing could start, is never written, with
/// or without the launch's restore pass having moved the phase first.
#[tokio::test]
async fn a_session_that_has_yet_to_land_goes_back_on_the_queue_to_land() {
    for phase in [
        IndependentPhase::Integrating,
        IndependentPhase::AwaitingIntegration,
    ] {
        let (store, branch) = store_with_branch();
        let session = interrupted(&store, &branch.id, phase, Some("acp-1"), "/tmp");
        let plan = planned(&store, &[&session]);
        assert_eq!(plan[0].action, LaunchAction::RequeueToLand);

        let (outcome, resumes) = run(&store, &plan).await;

        assert_eq!(outcome.requeued, std::slice::from_ref(&session.id));
        assert!(outcome.resumed.is_empty() && outcome.failed.is_empty());
        assert_eq!(resumes, 0, "never resumed where it stopped");
        let after = row(&store, &session.id);
        assert_eq!(after.status, SessionStatus::Queued);
        assert_eq!(
            after.independent_phase,
            Some(IndependentPhase::AwaitingIntegration)
        );
        assert_eq!(after.completion_reason, None);
        assert_eq!(after.owner_pid, None);
        assert_eq!(after.created_at, session.created_at, "keeps its place");
        assert_eq!(after.agent_id.as_deref(), Some("acp-1"));
        // What the drain looks for to hand the row to the integration.
        assert_eq!(
            store
                .get_queued_sessions_for_branch_worktree(&branch.id)
                .unwrap()
                .into_iter()
                .map(|queued| queued.id)
                .collect::<Vec<_>>(),
            std::slice::from_ref(&session.id)
        );
    }
}

/// A session the quit cut off while implementing resumes its conversation
/// in its side worktree, still implementing.
#[tokio::test]
async fn an_implementing_session_with_a_conversation_resumes_in_its_worktree() {
    let (store, branch) = store_with_branch();
    let session = interrupted(
        &store,
        &branch.id,
        IndependentPhase::Implementing,
        Some("acp-1"),
        "/tmp",
    );
    let plan = planned(&store, &[&session]);
    assert_eq!(plan[0].action, LaunchAction::Resume);

    let (outcome, resumes) = run(&store, &plan).await;

    assert_eq!(
        outcome.resumed,
        std::slice::from_ref(&session.id),
        "{outcome:?}"
    );
    assert_eq!(resumes, 1);
    let after = row(&store, &session.id);
    assert_eq!(after.status, SessionStatus::Running);
    assert_eq!(
        after.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert_eq!(after.working_dir, "/tmp");
}

/// One that never reached its agent starts over from the queue, as a
/// serial session does. The start makes its side worktree again.
#[tokio::test]
async fn an_implementing_session_without_a_conversation_is_requeued_to_start_over() {
    let (store, branch) = store_with_branch();
    let session = interrupted(
        &store,
        &branch.id,
        IndependentPhase::Implementing,
        None,
        "/nonexistent/independent/never-made",
    );
    let plan = planned(&store, &[&session]);
    assert_eq!(plan[0].action, LaunchAction::Requeue);

    let (outcome, resumes) = run(&store, &plan).await;

    assert_eq!(outcome.requeued, std::slice::from_ref(&session.id));
    assert_eq!(resumes, 0);
    let after = row(&store, &session.id);
    assert_eq!(after.status, SessionStatus::Queued);
    assert_eq!(
        after.independent_phase,
        Some(IndependentPhase::Implementing)
    );
}

/// A session whose side worktree is gone cannot continue where it
/// stopped. It is left as the quit ended it, and the reason says what
/// happened to it.
#[tokio::test]
async fn an_implementing_session_whose_worktree_is_gone_is_left_with_the_reason() {
    let (store, branch) = store_with_branch();
    let session = interrupted(
        &store,
        &branch.id,
        IndependentPhase::Implementing,
        Some("acp-1"),
        "/nonexistent/independent/gone",
    );
    let plan = planned(&store, &[&session]);

    let (outcome, resumes) = run(&store, &plan).await;

    assert_eq!(resumes, 0);
    assert!(outcome.resumed.is_empty() && outcome.requeued.is_empty());
    let (skipped, reason) = &outcome.skipped[0];
    assert_eq!(skipped, &session.id);
    assert!(reason.contains("private worktree is gone"), "{reason}");
    assert_eq!(row(&store, &session.id).status, SessionStatus::Cancelled);
}

/// A session whose commits had landed is left alone, with the reason.
#[tokio::test]
async fn a_session_that_has_landed_is_left_alone() {
    let (store, branch) = store_with_branch();
    let session = interrupted(
        &store,
        &branch.id,
        IndependentPhase::Integrated,
        Some("acp-1"),
        "/tmp",
    );
    let plan = planned(&store, &[&session]);

    let (outcome, resumes) = run(&store, &plan).await;

    assert_eq!(resumes, 0);
    assert_eq!(
        outcome.skipped,
        [(session.id.clone(), INTEGRATED_REASON.to_string())]
    );
    let after = row(&store, &session.id);
    assert_eq!(after.status, SessionStatus::Cancelled);
    assert_eq!(after.independent_phase, Some(IndependentPhase::Integrated));
}
