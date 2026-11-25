//! Tests for the start of an independent commit session's implementation:
//! the mode a start resolves to, the rows the two inserts write for it, the
//! prompt paragraph, and the claim a queued row's start makes.
//!
//! The start itself runs behind a real `AppHandle` (the worktree, the
//! prerun actions, the agent), which no test here has. What it must not
//! get wrong is pinned on its source instead: the order of the claim, the
//! liveness hold and the handoff. The worktree is tested where it is made
//! (`branches`), the turn's end where it is decided
//! (`session_runner::independent`).

use std::path::Path;
use std::sync::Arc;

use tauri::Manager;

use super::super::{
    build_full_prompt_with_pikchr_reference, insert_queued_branch_session,
    insert_running_branch_session, queued_start_kind, should_queue_branch_session_start_as,
    QueuedSessionStartMode, QueuedStartKind, PENDING_BRANCH_START_AGENT_ID_PREFIX,
};
use super::*;
use crate::session_queue::kick::{BranchQueueKicker, KickSource};
use crate::session_queue::sweep::reconcile_stranded_running_sessions;
use crate::session_runner::SessionRegistry;
use crate::store::{IndependentPhase, SessionStatus};

const BASE: &str = "1111111111111111111111111111111111111111";

struct Fixture {
    store: Arc<Store>,
    branch: store::Branch,
}

/// A local branch with a worktree: somewhere a session can start.
fn fixture() -> Fixture {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&branch.project_id, "/tmp/staged-independent-test-worktree")
        .with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();
    Fixture { store, branch }
}

fn remote_fixture() -> Fixture {
    let store = Arc::new(Store::in_memory().unwrap());
    let mut project = store::Project::new("owner/repo");
    project.location = store::ProjectLocation::Remote;
    store.create_project(&project).unwrap();
    let mut branch = store::Branch::new_remote(&project.id, "feature", "main", "workspace");
    branch.workspace_status = Some(store::WorkspaceStatus::Running);
    store.create_branch(&branch).unwrap();
    Fixture { store, branch }
}

impl Fixture {
    fn session(&self, id: &str) -> store::Session {
        self.store.get_session(id).unwrap().unwrap()
    }

    fn resolve(
        &self,
        session_type: &BranchSessionType,
        requested: Option<CommitMode>,
    ) -> Result<CommitMode, String> {
        resolve_commit_mode(&self.store, &self.branch.id, session_type, requested)
    }

    fn insert_running(&self, commit_mode: CommitMode) -> CreatedBranchSession {
        let target = resolve_branch_session_target(&self.store, &self.branch.id).unwrap();
        insert_running_branch_session(
            &self.store,
            &Arc::new(SessionRegistry::new()),
            &target,
            "make the change",
            &BranchSessionType::Commit,
            commit_mode,
            None,
            &[],
            None,
            None,
            None,
        )
        .unwrap()
    }

    fn insert_queued(&self, commit_mode: CommitMode) -> store::Session {
        let response = insert_queued_branch_session(
            &self.store,
            None,
            &self.branch.id,
            "make the change",
            &BranchSessionType::Commit,
            commit_mode,
            None,
            &[],
            None,
            None,
            None,
        )
        .unwrap();
        self.session(&response.session_id)
    }

    /// A serial commit session at work in the branch's own worktree.
    fn running_serial_commit(&self) -> store::Session {
        let session =
            store::Session::new_running("commit", Path::new("/tmp")).with_branch(&self.branch.id);
        self.store.create_session(&session).unwrap();
        let commit = store::Commit::new_pending(&self.branch.id).with_session(&session.id);
        self.store.create_commit(&commit).unwrap();
        session
    }
}

fn mock_app_with(kicker: &Arc<BranchQueueKicker>) -> tauri::App<tauri::test::MockRuntime> {
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app");
    app.manage(Arc::clone(kicker));
    app
}

/// The body of `name` in `source`: from its signature to the first line
/// that closes a top-level item.
fn function_body<'a>(source: &'a str, name: &str) -> &'a str {
    let body = &source[source.find(name).unwrap_or_else(|| panic!("{name}"))..];
    &body[..body.find("\n}\n").expect("end of function")]
}

// ---------------------------------------------------------------------------
// The mode
// ---------------------------------------------------------------------------

/// No caller passes a mode yet, and none of them may change what it starts.
#[test]
fn a_start_that_asks_for_no_mode_is_serial() {
    let f = fixture();
    for session_type in [
        BranchSessionType::Commit,
        BranchSessionType::Note,
        BranchSessionType::Review,
    ] {
        assert_eq!(f.resolve(&session_type, None), Ok(CommitMode::Serial));
        assert_eq!(
            f.resolve(&session_type, Some(CommitMode::Serial)),
            Ok(CommitMode::Serial)
        );
        assert_eq!(
            CommitMode::Serial.schedule_kind(&session_type),
            session_type.schedule_kind()
        );
    }
}

#[test]
fn only_a_commit_session_on_a_local_branch_runs_in_parallel() {
    let f = fixture();
    assert_eq!(
        f.resolve(&BranchSessionType::Commit, Some(CommitMode::Independent)),
        Ok(CommitMode::Independent)
    );
    // A note and a review make nothing to land.
    for session_type in [BranchSessionType::Note, BranchSessionType::Review] {
        assert!(f
            .resolve(&session_type, Some(CommitMode::Independent))
            .is_err());
    }

    // A remote branch has one clone and no worktrees. The refusal is its
    // own function so a caller with a serial fallback can ask first.
    let remote = remote_fixture();
    assert!(independent_mode_refusal(&f.branch).is_none());
    let refusal = independent_mode_refusal(&remote.branch).expect("refused");
    assert_eq!(
        remote.resolve(&BranchSessionType::Commit, Some(CommitMode::Independent)),
        Err(refusal.to_string())
    );
    // Refused, not quietly made serial: nothing was inserted either way.
    assert!(remote
        .store
        .get_queued_sessions_for_branch(&remote.branch.id)
        .unwrap()
        .is_empty());
}

/// The mode is spelled the way the tool arguments will spell it.
#[test]
fn the_mode_deserializes_from_snake_case() {
    assert_eq!(
        serde_json::from_str::<CommitMode>("\"independent\"").unwrap(),
        CommitMode::Independent
    );
    assert_eq!(
        serde_json::from_str::<CommitMode>("\"serial\"").unwrap(),
        CommitMode::Serial
    );
    assert_eq!(CommitMode::default(), CommitMode::Serial);
}

/// An independent start asks for a parallel slot, so a branch busy in its
/// own worktree takes it at once where it queues a serial commit.
#[test]
fn an_independent_start_does_not_queue_behind_the_branchs_own_work() {
    let f = fixture();
    f.running_serial_commit();

    let independent = CommitMode::Independent.schedule_kind(&BranchSessionType::Commit);
    assert_eq!(independent, BranchSessionScheduleKind::IndependentImplement);
    assert!(!should_queue_branch_session_start_as(&f.store, &f.branch.id, independent).unwrap());
    assert!(should_queue_branch_session_start_as(
        &f.store,
        &f.branch.id,
        CommitMode::Serial.schedule_kind(&BranchSessionType::Commit),
    )
    .unwrap());
}

// ---------------------------------------------------------------------------
// The rows
// ---------------------------------------------------------------------------

/// The immediate start's row: implementing from the first write, already
/// pointing at the side worktree it will be given, with no base until that
/// worktree exists.
#[test]
fn an_immediate_independent_start_inserts_an_implementing_row_in_its_side_worktree() {
    let f = fixture();
    let created = f.insert_running(CommitMode::Independent);
    let row = f.session(&created.session.id);

    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    assert_eq!(row.independent_base_sha, None);
    assert_eq!(
        row.agent_id.as_deref(),
        Some(created.start_agent_id.as_str())
    );

    let side_worktree = git::independent_worktree_path_for(&f.branch.project_id, &row.id).unwrap();
    assert_eq!(Path::new(&row.working_dir), side_worktree);
    assert!(side_worktree.ends_with(Path::new("independent").join(&row.id)));
    // Not the branch's worktree, where the serial rule did not let it in.
    assert_ne!(row.working_dir, "/tmp/staged-independent-test-worktree");

    // Its artifact is the pending commit a serial session gets.
    let commit = f.store.get_commit_by_session(&row.id).unwrap().unwrap();
    assert_eq!(commit.id, created.artifact_id);
    assert!(commit.sha.is_none());

    // It counts against the parallel cap, and not as work in the branch's
    // worktree.
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        1
    );
}

/// The side worktree keeps the repository subpath the branch's sessions
/// run in.
#[test]
fn an_independent_sessions_working_dir_keeps_the_project_subpath() {
    let store = Arc::new(Store::in_memory().unwrap());
    let mut project = store::Project::new("owner/repo");
    project.subpath = Some("apps/staged".to_string());
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();

    let working_dir =
        independent_session_working_dir(&store, &project, &branch, "session-1").unwrap();
    assert_eq!(
        working_dir,
        git::independent_worktree_path_for(&project.id, "session-1")
            .unwrap()
            .join("apps/staged")
    );
    // An id that cannot name a directory is refused, not sanitized.
    assert!(independent_session_working_dir(&store, &project, &branch, "../escape").is_err());
}

#[test]
fn a_queued_independent_start_inserts_an_implementing_row() {
    let f = fixture();
    let row = f.insert_queued(CommitMode::Independent);
    assert_eq!(row.status, SessionStatus::Queued);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    assert_eq!(row.independent_base_sha, None);
    assert!(f.store.get_commit_by_session(&row.id).unwrap().is_some());
    // Queued, it holds no parallel slot.
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        0
    );
}

/// The serial inserts write what they always wrote.
#[test]
fn serial_inserts_carry_no_independent_phase() {
    let f = fixture();
    let running = f.insert_running(CommitMode::Serial);
    let running = f.session(&running.session.id);
    assert_eq!(running.independent_phase, None);
    assert_eq!(running.working_dir, "/tmp/staged-independent-test-worktree");

    let queued = f.insert_queued(CommitMode::Serial);
    assert_eq!(queued.independent_phase, None);
}

// ---------------------------------------------------------------------------
// The prompt
// ---------------------------------------------------------------------------

#[test]
fn the_implementation_guidance_says_where_the_agent_is_and_what_to_leave() {
    let guidance = implementation_guidance(BASE);
    for needle in [
        "private git worktree",
        "detached HEAD",
        BASE,
        "other sessions may change it",
        "Commit everything that is meant to land",
        "leave this worktree clean",
        "do not push",
        "any other worktree",
        "apply your commits to the branch",
    ] {
        assert!(guidance.contains(needle), "missing {needle:?}: {guidance}");
    }
}

/// The paragraph is part of the action instructions of an independent
/// session's prompt, after the commit instructions, and of no other prompt.
#[test]
fn only_an_independent_sessions_prompt_carries_the_implementation_guidance() {
    let prompt = |independent_base_sha: Option<&str>| {
        build_full_prompt_with_pikchr_reference(
            "make the change",
            "project info",
            "history",
            &BranchSessionType::Commit,
            None,
            Some("main"),
            "",
            false,
            None,
            "",
            independent_base_sha,
        )
    };

    let serial = prompt(None);
    assert!(!serial.contains("private git worktree"));

    let independent = prompt(Some(BASE));
    let guidance_at = independent
        .find(&implementation_guidance(BASE))
        .expect("guidance");
    let commit_instructions_at = independent
        .find("create a commit with a conventional commit message")
        .expect("commit instructions");
    let action_end = independent.find("</action>").expect("action tag");
    assert!(commit_instructions_at < guidance_at && guidance_at < action_end);
    // The rest of the prompt is the serial one.
    assert_eq!(
        independent.replace(&format!("\n\n{}", implementation_guidance(BASE)), ""),
        serial
    );
}

// ---------------------------------------------------------------------------
// The queued start
// ---------------------------------------------------------------------------

/// The claim sequence `start_queued_implementation` runs, at the store: the
/// row is `running` in the implementing phase with the temporary startup
/// marker, so the second phase's ownership checks hold; nothing about its
/// place in the queue moved; and the liveness hold taken before the claim
/// is what keeps the sweep off it while its worktree is made.
#[test]
fn a_claimed_queued_implementation_is_owned_by_its_start_and_live_for_the_sweep() {
    let f = fixture();
    // The branch's own worktree is busy: no reason for the claim to wait.
    let serial = f.running_serial_commit();
    let queued = f.insert_queued(CommitMode::Independent);
    assert_eq!(queued_start_kind(&queued), QueuedStartKind::Fresh);

    let registry = Arc::new(SessionRegistry::new());
    let _serial_runner = registry.register_external(&serial.id);
    let kicker = Arc::new(BranchQueueKicker::recording());
    let app = mock_app_with(&kicker);

    let start_agent_id = new_pending_branch_start_agent_id();
    let liveness = registry.hold(&queued.id);
    let claim = QueuedSessionClaim::new(
        &f.branch.id,
        &queued.id,
        BranchSessionScheduleKind::IndependentImplement,
        QueuedSessionStartMode::Drain,
    );
    assert_eq!(claim.claim(&f.store), Ok(QueuedSessionStart::Started));
    assert!(f
        .store
        .mark_claimed_session_start(&queued.id, queued.agent_id.as_deref(), &start_agent_id)
        .unwrap());

    let row = f.session(&queued.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    assert_eq!(row.created_at, queued.created_at);
    assert!(row
        .agent_id
        .as_deref()
        .is_some_and(|id| id.starts_with(PENDING_BRANCH_START_AGENT_ID_PREFIX)));
    assert!(branch_session_start_still_owned(&f.store, &queued.id, &start_agent_id).unwrap());

    // Minutes of checkout and prerun actions later, the row is still the
    // start's: held, so not stranded.
    assert!(reconcile_stranded_running_sessions(&f.store, &registry, app.handle()).is_empty());
    assert_eq!(f.session(&queued.id).status, SessionStatus::Running);

    // A start that let go without finishing the row is what the sweep is
    // for, and ending it frees the slot through a kick.
    drop(liveness);
    assert_eq!(
        reconcile_stranded_running_sessions(&f.store, &registry, app.handle()),
        vec![queued.id.clone()]
    );
    assert_eq!(f.session(&queued.id).status, SessionStatus::Error);
    assert_eq!(
        kicker.kicked(),
        vec![(f.branch.id.clone(), KickSource::Sweep)]
    );
}

/// A Stop and Resume between the claim and the handoff put a new turn in
/// the row. The marker write is the compare-and-set that notices: it only
/// lands on the `running` row carrying the agent id the claim read.
#[test]
fn the_startup_marker_only_lands_on_the_row_the_claim_took() {
    let f = fixture();
    let queued = f.insert_queued(CommitMode::Independent);

    // Still queued: not this start's yet.
    assert!(!f
        .store
        .mark_claimed_session_start(&queued.id, None, "pending-branch-start:a")
        .unwrap());
    assert_eq!(f.session(&queued.id).agent_id, None);

    assert!(f.store.transition_queued_to_running(&queued.id).unwrap());
    let claimed = f.session(&queued.id);
    assert!(f
        .store
        .mark_claimed_session_start(&queued.id, None, "pending-branch-start:a")
        .unwrap());
    // The row no longer carries the agent id this second start read.
    assert!(!f
        .store
        .mark_claimed_session_start(&queued.id, None, "pending-branch-start:b")
        .unwrap());
    let row = f.session(&queued.id);
    assert_eq!(row.agent_id.as_deref(), Some("pending-branch-start:a"));
    // The sweep keys its write on `updated_at`; the marker leaves it alone.
    assert_eq!(row.updated_at, claimed.updated_at);

    // Nor on a row a Stop has ended.
    f.store
        .update_session_status(
            &queued.id,
            SessionStatus::Cancelled,
            None,
            Some(&store::CompletionReason::Interrupted),
        )
        .unwrap();
    assert!(!f
        .store
        .mark_claimed_session_start(
            &queued.id,
            Some("pending-branch-start:a"),
            "pending-branch-start:c"
        )
        .unwrap());
}

/// **No `.await` between the claim and the task that finishes the start**
/// (see `QueuedSessionClaim::claim`), and the hold taken before the claim
/// goes into that task with the row, so the row is live from `running` to
/// the runner's own registration without a gap.
#[test]
fn the_queued_start_claims_then_hands_off_without_awaiting() {
    let body = function_body(
        include_str!("../independent.rs"),
        "async fn start_queued_implementation(",
    );
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let hold = at("registry.hold(&session_id)");
    let claim = at("claim.claim(&store)");
    let marker = at(".mark_claimed_session_start(");
    let spawn = at("tauri::async_runtime::spawn(complete_running_branch_session_start(");
    let handed_over = at("_liveness: liveness");

    assert!(hold < claim, "the hold must be taken before the claim");
    assert!(claim < marker && marker < spawn);
    assert!(
        spawn < handed_over,
        "the hold must move into the task that finishes the start"
    );
    let after_claim = &body[claim + "claim.claim(&store)".len()..];
    assert!(
        !after_claim.contains(".await"),
        "the queued implementation start awaits after its claim: {after_claim}"
    );
    // Everything before the claim that can fail leaves the row queued for
    // the drain's bounded retries; after it, a failure ends the row.
    assert!(body[claim..spawn].contains("fail_claimed_queued_start("));
    assert!(!body[..claim].contains("fail_claimed_queued_start("));
}

/// The side worktree is made by the task that finishes the start, inside
/// the block whose failure ends the row and kicks the branch, and before
/// the context is built from the directory it creates.
#[test]
fn the_side_worktree_is_made_by_the_second_phase_before_its_context() {
    let body = function_body(
        include_str!("../../session_commands.rs"),
        "async fn complete_running_branch_session_start(",
    );
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let outcome = at("let outcome: Result<SecondPhaseOutcome, String> = async {");
    let worktree = at("independent::prepare_side_worktree(");
    let context = at("prepare_branch_session_start(");
    let owes_drain = at("let owes_drain = match outcome {");
    assert!(outcome < worktree && worktree < context && context < owes_drain);
    // A row that stopped being this start's while git worked still owes
    // the branch its drain: its parallel slot is free.
    assert!(body[worktree..context].contains("SecondPhaseOutcome::AlreadyEnded"));

    // Only store reads run before a claim; the worktree is not one.
    let queued_start = function_body(
        include_str!("../independent.rs"),
        "async fn start_queued_implementation(",
    );
    assert!(!queued_start.contains("prepare_side_worktree("));
}

/// In the worktree's preparation the base is recorded before the prerun
/// actions run, and only on a row that is still this start's.
#[test]
fn the_base_is_recorded_before_anything_runs_in_the_side_worktree() {
    let body = function_body(
        include_str!("../independent.rs"),
        "async fn prepare_side_worktree(",
    );
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let created = at("create_independent_worktree(");
    let owned = at("branch_session_start_still_owned(store, session_id, start_agent_id)?");
    let base = at(".set_session_independent_base_sha(");
    let prerun = at("run_prerun_actions_in_independent_worktree(");
    assert!(created < owned && owned < base && base < prerun);
}

/// A queued implementation is started by its own path, never by the one
/// that would run it in the branch's worktree, and a session waiting to
/// integrate is taken by the integration start before the path that
/// resumes a re-queued row.
#[test]
fn the_queued_start_routes_independent_rows_before_the_serial_path() {
    let body = function_body(
        include_str!("../../session_commands.rs"),
        "async fn start_queued_session_for_branch(",
    );
    let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));

    let claim_built = at("QueuedSessionClaim::new(");
    let waits = at("independent::waits_for_integration(&session)");
    let integration = at("integration::start_queued_integration(");
    let resume = at("start_requeued_session_for_branch(");
    let implementation = at("independent::start_queued_implementation(");
    let serial = at("session_runner::start_session(");
    assert!(claim_built < waits && waits < integration && integration < resume);
    assert!(resume < implementation && implementation < serial);
}

#[test]
fn only_a_parked_row_waits_for_integration() {
    let f = fixture();
    let implementing = f.insert_running(CommitMode::Independent);
    assert!(!waits_for_integration(&f.session(&implementing.session.id)));
    assert!(!waits_for_integration(
        &f.insert_queued(CommitMode::Independent)
    ));
    assert!(!waits_for_integration(&f.insert_queued(CommitMode::Serial)));

    // Its implementation turn ended with commits.
    assert!(f
        .store
        .set_session_independent_base_sha(&implementing.session.id, BASE)
        .unwrap());
    assert!(f
        .store
        .park_independent_session_for_integration(&implementing.session.id)
        .unwrap());
    let parked = f.session(&implementing.session.id);
    assert_eq!(parked.status, SessionStatus::Queued);
    assert!(waits_for_integration(&parked));
}

// ---------------------------------------------------------------------------
// Continuing a session whose side worktree is not there
// ---------------------------------------------------------------------------

/// An independent commit session that is still implementing, as its row
/// reads once its run has ended.
fn stopped_implementation(
    working_dir: &Path,
    base: Option<&str>,
    agent_id: Option<&str>,
) -> store::Session {
    let mut session = store::Session::new_running("parallel", working_dir).as_independent();
    session.status = SessionStatus::Error;
    session.independent_base_sha = base.map(str::to_string);
    session.agent_id = agent_id.map(str::to_string);
    session
}

/// A session whose side worktree could not be created has a working
/// directory that was never made, and no base. Continuing it says that,
/// not that some directory is missing. One that had its worktree and lost
/// it says that instead. A session whose worktree is there, and any
/// session that is not implementing in one, is not refused here.
#[test]
fn continuing_without_a_side_worktree_says_what_became_of_it() {
    let missing = Path::new("/nonexistent/independent/session-1");

    let never_made =
        missing_side_worktree_refusal(&stopped_implementation(missing, None, None)).unwrap();
    assert!(never_made.contains("was never created"), "{never_made}");
    assert!(never_made.contains("start a new session"), "{never_made}");
    assert!(
        never_made.contains("/nonexistent/independent/session-1"),
        "{never_made}"
    );

    let lost = missing_side_worktree_refusal(&stopped_implementation(
        missing,
        Some(BASE),
        Some("conversation-1"),
    ))
    .unwrap();
    assert!(lost.contains("private worktree is gone"), "{lost}");

    let there = std::env::temp_dir();
    assert_eq!(
        missing_side_worktree_refusal(&stopped_implementation(&there, Some(BASE), None)),
        None
    );
    // Past its implementation the session does not run in place at all,
    // and a serial session has no side worktree.
    let mut waiting = stopped_implementation(missing, Some(BASE), Some("conversation-1"));
    waiting.independent_phase = Some(IndependentPhase::AwaitingIntegration);
    assert_eq!(missing_side_worktree_refusal(&waiting), None);
    let mut serial = stopped_implementation(missing, None, None);
    serial.independent_phase = None;
    assert_eq!(missing_side_worktree_refusal(&serial), None);
}

/// The continue route and the launch resume claim through the gate. For a
/// session whose worktree was never made, it answers with that reason
/// before the one about a missing conversation, which says nothing of why.
#[test]
fn the_resume_gate_explains_a_side_worktree_that_was_never_made() {
    let f = fixture();
    let mut session =
        stopped_implementation(Path::new("/nonexistent/independent/session-1"), None, None)
            .with_branch(&f.branch.id);
    session.completion_reason = Some(store::CompletionReason::Crashed);
    f.store.create_session(&session).unwrap();
    let registry = Arc::new(SessionRegistry::new());

    let refused = match super::super::continue_resume_gate(&f.store, &registry, session).unwrap() {
        Err(refused) => refused,
        Ok(_) => panic!("a session with no worktree was claimed"),
    };

    let reason = refused.reason().expect("a reason").to_string();
    assert!(reason.contains("was never created"), "{reason}");
    assert!(!reason.contains("no agent conversation"), "{reason}");
}

/// Every resume prepares in `prepare_resume`, the UI's Continue included.
/// It refuses before anything is claimed or launched.
#[test]
fn prepare_resume_refuses_a_missing_side_worktree_before_it_does_anything() {
    let source = include_str!("../../session_commands.rs");
    let body = &source[source
        .find("\nasync fn prepare_resume(")
        .or_else(|| source.find("\npub(crate) async fn prepare_resume("))
        .or_else(|| source.find("fn prepare_resume("))
        .expect("prepare_resume")..];
    let refusal = body
        .find("independent::missing_side_worktree_refusal(session)")
        .expect("the refusal");
    let first_wait = body
        .find("stop_backfill_finished(&session_id).await;")
        .expect("the first await");
    assert!(refusal < first_wait);
}
