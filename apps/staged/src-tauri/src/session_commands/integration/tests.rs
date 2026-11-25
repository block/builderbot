//! Tests for getting an independent commit session through its branch's
//! queue to land: what its start is given, what sends it back to the
//! queue, and that nothing resumes it any other way.
//!
//! The start and the resume commands run behind the app's own handle,
//! which no test has, so what they must not get wrong (the order of the
//! claim, the follow-up and the handoff, and where each command turns to
//! the queue) is pinned on their source. What they call is run for real.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tauri::Manager;

use super::super::{
    continue_resume_gate, prepare_resume, route_continue_session, ContinueOutcome, ContinueRoute,
    ContinueWaits, QueuedSessionStartMode, StoppedSessionPolicy,
};
use super::*;
use crate::rate_limit_scheduler::AUTO_RETRY_RESUME_PROMPT;
use crate::session_queue::kick::BranchQueueKicker;
use crate::session_runner::SessionRegistry;
use crate::store::{CompletionReason, Session};

const BASE: &str = "1111111111111111111111111111111111111111";
const MAIN_WORKTREE: &str = "/tmp/staged-integration-test-worktree";
const SIDE_WORKTREE: &str = "/tmp/staged-integration-test-side";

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
    let workdir = store::Workdir::new(&branch.project_id, MAIN_WORKTREE).with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();
    Fixture { store, branch }
}

impl Fixture {
    fn session(&self, id: &str) -> Session {
        self.store.get_session(id).unwrap().unwrap()
    }

    /// An independent session whose implementation turn is running.
    fn implementing(&self) -> Session {
        let session = Session::new_running("parallel", Path::new(SIDE_WORKTREE))
            .with_agent("conversation-1")
            .with_provider("claude")
            .as_independent()
            .with_branch(&self.branch.id);
        self.store.create_session(&session).unwrap();
        let commit = store::Commit::new_pending(&self.branch.id).with_session(&session.id);
        self.store.create_commit(&commit).unwrap();
        assert!(self
            .store
            .set_session_independent_base_sha(&session.id, BASE)
            .unwrap());
        self.session(&session.id)
    }

    /// One that has implemented and waits on the queue to land.
    fn waiting(&self) -> Session {
        let session = self.implementing();
        assert!(self
            .store
            .park_independent_session_for_integration(&session.id)
            .unwrap());
        self.session(&session.id)
    }

    /// One the queue has claimed: its integration is running.
    fn integrating(&self) -> Session {
        let session = self.waiting();
        assert!(self
            .store
            .claim_independent_session_for_integration(&session.id)
            .unwrap());
        self.session(&session.id)
    }

    /// One whose integration ended `status`, as the runner's terminal
    /// write leaves it: still in the integrating phase.
    fn ended_integrating(&self, status: SessionStatus) -> Session {
        let session = self.integrating();
        let (error, reason) = match status {
            SessionStatus::Error => (Some("did not land"), CompletionReason::TurnComplete),
            _ => (None, CompletionReason::Interrupted),
        };
        assert!(self
            .store
            .transition_from_running(&session.id, status, error, Some(&reason))
            .unwrap());
        self.session(&session.id)
    }

    /// One whose integration a provider limit paused, as the runner
    /// leaves it: waiting again, and `paused`.
    fn paused_integrating(&self) -> Session {
        let session = self.integrating();
        assert!(self
            .store
            .return_independent_session_to_awaiting_integration(&session.id)
            .unwrap());
        assert!(self
            .store
            .transition_running_to_rate_limited(&session.id, Some("limit"), Some("later"), None)
            .unwrap());
        self.session(&session.id)
    }

    /// One that has landed.
    fn integrated(&self) -> Session {
        let session = self.integrating();
        assert!(self
            .store
            .mark_independent_session_integrated(&session.id)
            .unwrap());
        assert!(self
            .store
            .transition_from_running(
                &session.id,
                SessionStatus::Completed,
                None,
                Some(&CompletionReason::TurnComplete),
            )
            .unwrap());
        self.session(&session.id)
    }

    fn queued_messages(&self, session_id: &str) -> Vec<String> {
        self.store
            .list_queued_session_messages(session_id)
            .unwrap()
            .into_iter()
            .map(|message| message.content)
            .collect()
    }
}

fn mock_app_with(kicker: &Arc<BranchQueueKicker>) -> tauri::App<tauri::test::MockRuntime> {
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app");
    app.manage(Arc::clone(kicker));
    app
}

fn function_body<'a>(source: &'a str, name: &str) -> &'a str {
    let body = &source[source.find(name).unwrap_or_else(|| panic!("{name}"))..];
    &body[..body.find("\n}\n").expect("end of function")]
}

// ---------------------------------------------------------------------------
// Which sessions go through the queue
// ---------------------------------------------------------------------------

/// Both integration phases, in any status; no other session.
#[test]
fn a_session_goes_through_the_queue_from_its_park_until_it_lands() {
    let f = fixture();
    assert!(!integrates_through_queue(&f.implementing()));
    assert!(integrates_through_queue(&f.waiting()));
    assert!(integrates_through_queue(&f.integrating()));
    for status in [SessionStatus::Cancelled, SessionStatus::Error] {
        assert!(integrates_through_queue(&f.ended_integrating(status)));
    }
    assert!(integrates_through_queue(&f.paused_integrating()));
    assert!(!integrates_through_queue(&f.integrated()));

    let serial = Session::new_running("commit", Path::new("/tmp")).with_branch(&f.branch.id);
    assert!(!integrates_through_queue(&serial));
}

/// An implementing session resumes in place, in its side worktree. From
/// its park on it does not, and once landed it has nothing to resume.
#[test]
fn only_a_session_still_implementing_is_resumed_in_place() {
    let f = fixture();
    let serial = Session::new_running("commit", Path::new("/tmp"));
    assert_eq!(direct_resume_refusal(&serial), None);
    assert_eq!(direct_resume_refusal(&f.implementing()), None);

    for session in [
        f.waiting(),
        f.ended_integrating(SessionStatus::Cancelled),
        f.ended_integrating(SessionStatus::Error),
        f.paused_integrating(),
    ] {
        let refusal = direct_resume_refusal(&session).expect("refused");
        assert!(
            refusal.contains("runs again from the branch's queue"),
            "{refusal}"
        );
    }
    let refusal = direct_resume_refusal(&f.integrated()).expect("refused");
    assert!(refusal.contains("have landed on the branch"), "{refusal}");
}

/// Every resume prepares in `prepare_resume`. It turns these sessions
/// away before it reads or waits for anything, so a path that did not
/// send the session to the queue cannot run it in its side worktree.
#[tokio::test(flavor = "current_thread")]
async fn preparing_a_resume_refuses_a_session_past_its_implementation() {
    let f = fixture();
    for session in [
        f.waiting(),
        f.ended_integrating(SessionStatus::Cancelled),
        f.paused_integrating(),
        f.integrated(),
    ] {
        let before = f.session(&session.id);
        let error = prepare_resume(&f.store, &session, Some(f.branch.id.clone()), None)
            .await
            .err()
            .expect("refused");
        assert!(error.contains("cannot be resumed"), "{error}");
        let after = f.session(&session.id);
        assert_eq!(after.status, before.status);
        assert_eq!(after.independent_phase, before.independent_phase);
    }
}

/// The gate launch resume and the continue route claim through claims
/// none of them either, and leaves the row as it was.
#[test]
fn the_resume_gate_claims_no_session_past_its_implementation() {
    let f = fixture();
    let registry = Arc::new(SessionRegistry::new());

    for session in [
        f.ended_integrating(SessionStatus::Cancelled),
        f.ended_integrating(SessionStatus::Error),
        f.paused_integrating(),
    ] {
        let status = session.status.clone();
        let refused = continue_resume_gate(&f.store, &registry, session.clone())
            .unwrap()
            .expect_err("not claimed");
        assert!(
            matches!(refused, ContinueOutcome::Blocked { .. }),
            "{refused:?}"
        );
        assert_eq!(f.session(&session.id).status, status);
    }

    let landed = f.integrated();
    let refused = continue_resume_gate(&f.store, &registry, landed.clone())
        .unwrap()
        .expect_err("not claimed");
    assert!(
        matches!(refused, ContinueOutcome::NotResumable { .. }),
        "{refused:?}"
    );
    assert_eq!(f.session(&landed.id).status, SessionStatus::Completed);
}

// ---------------------------------------------------------------------------
// What the start is given
// ---------------------------------------------------------------------------

/// The conversation is loaded where the session implemented, the branch's
/// own worktree is where the commits go and are read from, and the base is
/// the one recorded when the side worktree was made.
#[test]
fn the_integration_is_configured_from_the_row_and_the_branch() {
    let f = fixture();
    let session = f.waiting();

    let config = integration_config(&f.store, &f.branch.id, &session, 0, Instant::now()).unwrap();

    assert_eq!(config.session_id, session.id);
    assert_eq!(config.branch_id, f.branch.id);
    assert_eq!(config.project_id, f.branch.project_id);
    assert_eq!(config.branch_name, "feature");
    assert_eq!(config.working_dir, Path::new(SIDE_WORKTREE));
    assert_eq!(config.main_worktree, Path::new(MAIN_WORKTREE));
    assert_eq!(config.commit_dir, Path::new(MAIN_WORKTREE));
    assert_eq!(config.base_sha.as_deref(), Some(BASE));
    assert_eq!(config.agent_session_id, "conversation-1");
    assert_eq!(config.provider.as_deref(), Some("claude"));
    assert!(config.queued_message.is_none());
    assert_eq!(config.load_not_before, None);
}

/// A row with no conversation to load cannot land its commits with one. It
/// is an error before the claim, which leaves the row queued for the
/// drain's bounded retries to give up on.
#[test]
fn a_session_with_no_conversation_is_not_configured() {
    let f = fixture();
    let session = f.waiting();
    let mut without = session.clone();
    without.agent_id = None;
    let error = integration_config(&f.store, &f.branch.id, &without, 0, Instant::now())
        .err()
        .expect("refused");
    assert!(error.contains("no agent conversation"), "{error}");

    let mut pending = session;
    pending.agent_id = Some(format!(
        "{}abc",
        super::super::PENDING_BRANCH_START_AGENT_ID_PREFIX
    ));
    assert!(integration_config(&f.store, &f.branch.id, &pending, 0, Instant::now()).is_err());
}

/// A harness that refuses to load a conversation straight after its last
/// turn is given the rest of its settle time, counted from the row's last
/// write. Every other harness, and a row written long enough ago, waits
/// for nothing.
#[test]
fn the_wait_for_the_harness_is_what_is_left_of_its_settle_time() {
    let settle = acp_client::session_reload_settle_time("codex").expect("codex waits");
    let now = Instant::now();
    let mut session = Session::new_queued("parallel").with_provider("codex");
    session.updated_at = 1_000_000;

    let just_ended = load_not_before(&session, session.updated_at, now).expect("waits");
    assert_eq!(just_ended, now + settle);

    let since = Duration::from_secs(2);
    let a_little_later = session.updated_at + since.as_millis() as i64;
    assert_eq!(
        load_not_before(&session, a_little_later, now),
        Some(now + settle - since)
    );

    let long_after = session.updated_at + settle.as_millis() as i64;
    assert_eq!(load_not_before(&session, long_after, now), None);
    // A clock that went backwards is no reason to wait longer than the
    // settle time.
    assert_eq!(
        load_not_before(&session, session.updated_at - 60_000, now),
        Some(now + settle)
    );

    session.provider = Some("claude".to_string());
    assert_eq!(load_not_before(&session, session.updated_at, now), None);
    session.provider = None;
    assert_eq!(load_not_before(&session, session.updated_at, now), None);
}

// ---------------------------------------------------------------------------
// The queued start
// ---------------------------------------------------------------------------

/// The claim of a waiting row is the integration's start: the row is
/// `running` in the integrating phase in one write, as the branch's one
/// exclusive session, and a follow-up claimed before it stays claimed for
/// the turn.
#[test]
fn claiming_a_waiting_row_starts_its_integration() {
    let f = fixture();
    let session = f.waiting();
    f.store
        .add_queued_session_message_for_integration(
            &session.id,
            "also update the docs",
            &[],
            Some(&f.branch.id),
        )
        .unwrap();
    let schedule =
        match super::super::resolve_branch_session_schedule(&f.store, &f.branch.id, &session)
            .unwrap()
        {
            super::super::BranchSessionLink::Scheduled(schedule) => schedule,
            _ => panic!("the session is on the branch"),
        };
    assert_eq!(
        schedule.kind,
        super::super::BranchSessionScheduleKind::Commit
    );

    // The order the start keeps: the follow-up first, while the row is not
    // running, then the row.
    let follow_up = f
        .store
        .claim_oldest_queued_session_message(&session.id)
        .unwrap()
        .expect("claimed");
    let claim = QueuedSessionClaim::new(
        &f.branch.id,
        &session.id,
        schedule.kind,
        QueuedSessionStartMode::Drain,
    );
    assert_eq!(claim.claim(&f.store).unwrap(), QueuedSessionStart::Started);

    let row = f.session(&session.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrating));
    assert_eq!(follow_up.content, "also update the docs");
    // Running now, so nothing else can take a follow-up of its from under
    // the turn.
    assert!(f
        .store
        .claim_oldest_queued_session_message(&session.id)
        .unwrap()
        .is_none());

    // A second claim of the same row is not a start.
    let again = QueuedSessionClaim::new(
        &f.branch.id,
        &session.id,
        schedule.kind,
        QueuedSessionStartMode::Drain,
    );
    assert_ne!(again.claim(&f.store).unwrap(), QueuedSessionStart::Started);
}

/// The start reads and waits before its claim, claims the follow-up after
/// its last wait and before the row, gives it back when the row is not
/// its to start, and hands the claimed row to the runner without awaiting.
#[test]
fn the_queued_start_claims_last_and_hands_over_without_awaiting() {
    let body = function_body(
        include_str!("../integration.rs"),
        "pub(super) async fn start_queued_integration(",
    );
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let configured = at("integration_config(");
    let identity = at("git_identity_env_off_runtime().await");
    let follow_up = at(".claim_oldest_queued_session_message(&session_id)");
    let hold = at("registry.hold(&session_id)");
    let claim = at("claim.claim(&store)");
    let running = at("session_runner::emit_session_running(");
    let handoff = at("session_runner::integration::start_integration_session(");
    assert!(configured < identity && identity < follow_up);
    assert!(follow_up < hold && hold < claim);
    assert!(claim < running && running < handoff);
    assert!(
        !body[follow_up..].contains(".await"),
        "nothing awaits once the follow-up is claimed"
    );
    assert_eq!(body.matches(".await").count(), 1);
    // Both ways out of a claim that did not start give the follow-up back.
    let not_started = &body[claim..running];
    assert_eq!(not_started.matches("release_follow_up(None);").count(), 2);
    // The claim is the only write of the phase.
    assert!(!body.contains("claim_independent_session_for_integration"));
}

/// A waiting row is handed to the integration start by the queued start
/// before any other path can take it, with the claim the others use.
#[test]
fn the_queued_start_routes_a_waiting_row_to_its_integration() {
    let body = function_body(
        include_str!("../../session_commands.rs"),
        "async fn start_queued_session_for_branch(",
    );
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let claim_built = at("QueuedSessionClaim::new(");
    let waits = at("independent::waits_for_integration(&session)");
    let integration = at("integration::start_queued_integration(");
    let resume = at("start_requeued_session_for_branch(");
    assert!(claim_built < waits && waits < integration && integration < resume);
    assert!(!body.contains("return Ok(QueuedSessionStart::Skipped)"));
}

// ---------------------------------------------------------------------------
// Back to the queue
// ---------------------------------------------------------------------------

/// A message for a session that is waiting is queued for the request to
/// land, and the row keeps its place: nothing is re-queued or kicked.
#[test]
fn a_message_for_a_waiting_session_is_queued_and_the_row_stays_put() {
    let f = fixture();
    let kicker = Arc::new(BranchQueueKicker::recording());
    let app = mock_app_with(&kicker);
    let session = f.waiting();

    let queued = queue_for_integration(
        &f.store,
        app.handle(),
        &session,
        "also update the docs",
        &["image-1".to_string()],
    )
    .unwrap()
    .expect("a follow-up");

    assert_eq!(queued.content, "also update the docs");
    assert_eq!(queued.image_ids, vec!["image-1".to_string()]);
    assert_eq!(queued.branch_id.as_deref(), Some(&*f.branch.id));
    assert_eq!(f.queued_messages(&session.id), vec!["also update the docs"]);
    let row = f.session(&session.id);
    assert_eq!(row.status, SessionStatus::Queued);
    assert_eq!(row.created_at, session.created_at);
    assert!(kicker.kicked().is_empty());

    // A bare Resume on a row that is already waiting has nothing to do.
    let nothing = queue_for_integration(
        &f.store,
        app.handle(),
        &session,
        AUTO_RETRY_RESUME_PROMPT,
        &[],
    )
    .unwrap();
    assert!(nothing.is_none());
    assert_eq!(f.queued_messages(&session.id).len(), 1);
    assert!(kicker.kicked().is_empty());
}

/// Retry: a bare Resume on an integration that was stopped, failed or
/// paused puts the row back on the queue in the waiting phase, in its old
/// place, and kicks the branch. The Resume button's prompt is not queued.
#[test]
fn a_bare_resume_sends_a_stopped_integration_back_to_the_queue() {
    for ended in ["cancelled", "error", "paused"] {
        let f = fixture();
        let kicker = Arc::new(BranchQueueKicker::recording());
        let app = mock_app_with(&kicker);
        let session = match ended {
            "cancelled" => f.ended_integrating(SessionStatus::Cancelled),
            "error" => f.ended_integrating(SessionStatus::Error),
            _ => f.paused_integrating(),
        };

        let queued = queue_for_integration(
            &f.store,
            app.handle(),
            &session,
            &format!("  {AUTO_RETRY_RESUME_PROMPT}\n"),
            &[],
        )
        .unwrap();

        assert!(queued.is_none(), "{ended}");
        assert!(f.queued_messages(&session.id).is_empty(), "{ended}");
        let row = f.session(&session.id);
        assert_eq!(row.status, SessionStatus::Queued, "{ended}");
        assert_eq!(
            row.independent_phase,
            Some(IndependentPhase::AwaitingIntegration),
            "{ended}"
        );
        assert_eq!(row.error_message, None, "{ended}");
        assert_eq!(row.created_at, session.created_at, "{ended}");
        assert_eq!(
            kicker.kicked(),
            vec![(f.branch.id.clone(), KickSource::IntegrationRequeued)],
            "{ended}"
        );
        // It is the next thing the branch's queue starts.
        assert_eq!(
            super::super::claim_startable_queued_sessions(&f.store, &f.branch.id).unwrap(),
            vec![session.id.clone()],
            "{ended}"
        );
        assert_eq!(
            f.session(&session.id).independent_phase,
            Some(IndependentPhase::Integrating),
            "{ended}"
        );
    }
}

/// A follow-up message to a failed integration does both: it is queued for
/// the next attempt, and the row goes back on the queue.
#[test]
fn a_follow_up_to_a_failed_integration_is_queued_and_retries_it() {
    let f = fixture();
    let kicker = Arc::new(BranchQueueKicker::recording());
    let app = mock_app_with(&kicker);
    let session = f.ended_integrating(SessionStatus::Error);

    let queued = queue_for_integration(
        &f.store,
        app.handle(),
        &session,
        "keep their rename and adapt yours",
        &[],
    )
    .unwrap();

    assert!(queued.is_some());
    assert_eq!(
        f.queued_messages(&session.id),
        vec!["keep their rename and adapt yours"]
    );
    assert_eq!(f.session(&session.id).status, SessionStatus::Queued);
    assert_eq!(
        kicker.kicked(),
        vec![(f.branch.id.clone(), KickSource::IntegrationRequeued)]
    );
    // The start claims it for the turn's prompt.
    let claimed = f
        .store
        .claim_oldest_queued_session_message(&session.id)
        .unwrap()
        .expect("claimable while the row waits");
    assert_eq!(claimed.content, "keep their rename and adapt yours");
}

/// A live integration takes a message through its connection, and one
/// that has landed takes none: neither is sent back to the queue.
#[test]
fn a_running_or_landed_session_is_not_sent_back() {
    let f = fixture();
    let kicker = Arc::new(BranchQueueKicker::recording());
    let app = mock_app_with(&kicker);

    let running = f.integrating();
    let Err(error) = queue_for_integration(&f.store, app.handle(), &running, "hello", &[]) else {
        panic!("refused");
    };
    assert_eq!(error, super::super::SESSION_ALREADY_RUNNING_ERROR);
    assert_eq!(f.session(&running.id).status, SessionStatus::Running);

    let landed = f.integrated();
    assert!(queue_for_integration(&f.store, app.handle(), &landed, "hello", &[]).is_err());
    assert_eq!(f.session(&landed.id).status, SessionStatus::Completed);

    assert!(f.queued_messages(&running.id).is_empty());
    assert!(f.queued_messages(&landed.id).is_empty());
    assert!(kicker.kicked().is_empty());
}

// ---------------------------------------------------------------------------
// Continue
// ---------------------------------------------------------------------------

async fn route(f: &Fixture, session_id: &str, policy: StoppedSessionPolicy) -> ContinueRoute {
    route_continue_session(
        &f.store,
        &Arc::new(SessionRegistry::new()),
        session_id,
        "also update the docs",
        &[],
        ContinueWaits::uniform(Duration::from_millis(200)),
        policy,
    )
    .await
    .unwrap()
}

/// A continue that may resume sends a session that is waiting, or whose
/// integration stopped, to the queue with the message, without claiming
/// the row. An ordinary queued row is still refused.
#[tokio::test(flavor = "current_thread")]
async fn a_continue_routes_an_unlanded_session_to_the_queue() {
    let f = fixture();
    for session in [
        f.waiting(),
        f.ended_integrating(SessionStatus::Cancelled),
        f.ended_integrating(SessionStatus::Error),
        f.paused_integrating(),
    ] {
        match route(&f, &session.id, StoppedSessionPolicy::Resume).await {
            ContinueRoute::QueueForIntegration(routed) => assert_eq!(routed.id, session.id),
            other => panic!("expected the queue, got {other:?}"),
        }
        assert_eq!(f.session(&session.id).status, session.status);
    }

    let queued = Session::new_queued("commit").with_branch(&f.branch.id);
    f.store.create_session(&queued).unwrap();
    assert!(matches!(
        route(&f, &queued.id, StoppedSessionPolicy::Resume).await,
        ContinueRoute::Delivered(ContinueOutcome::RejectedQueued)
    ));
}

/// The composer's "Send" only delivers live. It answers as it does for any
/// other row, and the composer's own resume then sends the session to the
/// queue (`resume_or_queue_session_for_store`).
#[tokio::test(flavor = "current_thread")]
async fn a_live_only_send_leaves_an_unlanded_session_to_the_resume() {
    let f = fixture();
    let waiting = f.waiting();
    assert!(matches!(
        route(&f, &waiting.id, StoppedSessionPolicy::Refuse).await,
        ContinueRoute::Delivered(ContinueOutcome::RejectedQueued)
    ));
    let stopped = f.ended_integrating(SessionStatus::Cancelled);
    assert!(matches!(
        route(&f, &stopped.id, StoppedSessionPolicy::Refuse).await,
        ContinueRoute::Delivered(ContinueOutcome::NotRunning { .. })
    ));
}

#[test]
fn the_new_delivery_has_its_own_wire_spelling() {
    assert_eq!(
        ContinueOutcome::QueuedForIntegration.delivery(),
        "queued_for_integration"
    );
    assert_eq!(ContinueOutcome::QueuedForIntegration.reason(), None);
}

/// Where each command turns to the queue, before it would resume: the
/// user's Resume, the continue that may resume, a queued follow-up sent
/// now, and the drain of follow-ups after a turn.
#[test]
fn every_resume_command_turns_to_the_queue_first() {
    let source = include_str!("../../session_commands.rs");

    let resume = function_body(
        source,
        "pub(crate) async fn resume_or_queue_session_for_store(",
    );
    let routed = resume
        .find("integration::queue_for_integration(")
        .expect("the resume sends the session to the queue");
    assert!(routed < resume.find("is_branch_transferring(").unwrap());
    assert!(routed < resume.find("resume_session_for_store(").unwrap());
    assert!(resume.contains("ResumeSessionOutcome::QueuedForIntegration {"));

    let continued = function_body(source, "pub(crate) async fn continue_session_for_store(");
    let routed = continued
        .find("ContinueRoute::QueueForIntegration(session) =>")
        .expect("the continue sends the session to the queue");
    assert!(routed < continued.find("resume_claimed_session_for_store(").unwrap());
    assert!(continued.contains("Ok(ContinueOutcome::QueuedForIntegration)"));

    let send = function_body(
        source,
        "pub(crate) async fn send_queued_session_message_for_store(",
    );
    let routed = send
        .find("integration::queue_for_integration(")
        .expect("a follow-up sent now sends the session to the queue");
    assert!(
        send.find("release_queued_session_message(&message.id, None)")
            .unwrap()
            < routed
    );
    assert!(routed < send.find("resume_session_for_store(").unwrap());

    let drain = function_body(
        source,
        "pub(crate) async fn drain_queued_message_for_session(",
    );
    let skipped = drain
        .find("integration::direct_resume_refusal(&session).is_some()")
        .expect("the drain leaves these sessions' follow-ups queued");
    assert!(skipped < drain.find(".claim_oldest_queued_session_message(").unwrap());
}
