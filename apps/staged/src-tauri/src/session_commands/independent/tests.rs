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
    insert_running_branch_session, queue_branch_session_for_store, queued_start_kind,
    should_queue_branch_session_start_as, BranchSessionLaunchStatus, BranchSessionResponse,
    QueuedSessionStartMode, QueuedStartKind, PENDING_BRANCH_START_AGENT_ID_PREFIX,
};
use super::*;
use crate::session_queue::kick::{BranchQueueKicker, KickSource};
use crate::session_queue::sweep::reconcile_stranded_running_sessions;
use crate::session_runner::SessionRegistry;
use crate::store::{IndependentPhase, SessionStatus};

const BASE: &str = "1111111111111111111111111111111111111111";

/// The agent a start without a provider is taken to run on in these tests.
const INSTALLED: &str = "codex";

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

    /// The mode a start by the app's own clients runs in, with Claude as
    /// its agent: an unavailable mode is an error.
    fn resolve(
        &self,
        session_type: &BranchSessionType,
        requested: Option<CommitMode>,
    ) -> Result<CommitMode, String> {
        self.resolve_as(
            session_type,
            requested,
            Some("claude"),
            UnavailableMode::Refuse,
        )
        .map(|resolved| resolved.mode)
    }

    /// The whole answer, for `provider` and either way of handling an
    /// unavailable mode. No agent is installed as far as these tests go:
    /// a start without a provider finds [`INSTALLED`] or nothing.
    fn resolve_as(
        &self,
        session_type: &BranchSessionType,
        requested: Option<CommitMode>,
        provider: Option<&str>,
        unavailable: UnavailableMode,
    ) -> Result<ResolvedCommitMode, String> {
        resolve_commit_mode_with(
            &self.store,
            &self.branch.id,
            session_type,
            requested,
            provider.map(str::to_string),
            unavailable,
            || Some(INSTALLED.to_string()),
        )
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

pub(super) fn mock_app_with(
    kicker: &Arc<BranchQueueKicker>,
) -> tauri::App<tauri::test::MockRuntime> {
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

/// A start that passes no mode starts what it always did.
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

/// The harness is the other thing that can rule the mode out: one that has
/// not been seen to land commits from a side worktree stays serial.
#[test]
fn only_a_harness_that_passed_the_two_directory_test_runs_in_parallel() {
    let f = fixture();
    let independent = |provider: Option<&str>| {
        f.resolve_as(
            &BranchSessionType::Commit,
            Some(CommitMode::Independent),
            provider,
            UnavailableMode::Refuse,
        )
    };

    for provider in ["claude", "codex", "goose"] {
        let resolved = independent(Some(provider)).unwrap();
        assert_eq!(resolved.mode, CommitMode::Independent, "{provider}");
        assert_eq!(resolved.provider.as_deref(), Some(provider));
        assert_eq!(resolved.serial_fallback_reason, None);
    }
    for provider in ["amp", "pi", "something-new"] {
        let error = independent(Some(provider)).unwrap_err();
        assert!(
            error.contains(&format!("not available with the `{provider}` agent")),
            "{error}"
        );
    }
    // A serial session runs on any of them.
    assert_eq!(
        f.resolve_as(
            &BranchSessionType::Commit,
            None,
            Some("amp"),
            UnavailableMode::Refuse
        )
        .unwrap()
        .mode,
        CommitMode::Serial
    );
}

/// A session started without a provider runs on the first one installed,
/// worked out when it starts. The mode has to be decided before that, so
/// the same agent is looked up for the decision and put on the row: the
/// harness that was checked is the one that runs.
#[test]
fn a_start_without_a_provider_is_decided_by_the_agent_it_would_run_on() {
    let f = fixture();
    let resolve = |first_installed: Option<&str>, provider: Option<&str>| {
        let looked_up = std::cell::Cell::new(false);
        let result = resolve_commit_mode_with(
            &f.store,
            &f.branch.id,
            &BranchSessionType::Commit,
            Some(CommitMode::Independent),
            provider.map(str::to_string),
            UnavailableMode::Refuse,
            || {
                looked_up.set(true);
                first_installed.map(str::to_string)
            },
        );
        (result, looked_up.get())
    };

    let (resolved, looked_up) = resolve(Some("claude"), None);
    let resolved = resolved.unwrap();
    assert!(looked_up);
    assert_eq!(resolved.mode, CommitMode::Independent);
    assert_eq!(resolved.provider.as_deref(), Some("claude"));

    // A blank provider is no provider.
    let (resolved, looked_up) = resolve(Some("claude"), Some("  "));
    assert!(looked_up);
    assert_eq!(resolved.unwrap().provider.as_deref(), Some("claude"));

    // The agent it would run on cannot take the mode.
    let (resolved, _) = resolve(Some("amp"), None);
    assert!(resolved.unwrap_err().contains("`amp`"));

    // Nothing is installed: there is no harness to say yes.
    let (resolved, _) = resolve(None, None);
    assert!(resolved.unwrap_err().contains("no installed agent"));

    // A start that names its provider never looks: the lookup runs every
    // known agent through a login shell.
    let (resolved, looked_up) = resolve(Some("amp"), Some("claude"));
    assert!(!looked_up);
    assert_eq!(resolved.unwrap().provider.as_deref(), Some("claude"));
}

/// Nothing but an independent request looks for the installed agents, and
/// a serial start keeps the provider it was given, none included.
#[test]
fn a_serial_start_never_looks_for_an_agent() {
    let f = fixture();
    for (requested, provider) in [
        (None, None),
        (Some(CommitMode::Serial), None),
        (None, Some("amp")),
    ] {
        let resolved = resolve_commit_mode_with(
            &f.store,
            &f.branch.id,
            &BranchSessionType::Commit,
            requested,
            provider.map(str::to_string),
            UnavailableMode::RunSerially,
            || panic!("a serial start has no use for the installed agents"),
        )
        .unwrap();
        assert_eq!(
            resolved,
            ResolvedCommitMode {
                mode: CommitMode::Serial,
                provider: provider.map(str::to_string),
                serial_fallback_reason: None,
            }
        );
    }
}

/// A caller that cannot see the branch or the agent beforehand gets a
/// serial session and the reason, where the app's own clients get an
/// error: a remote branch, and a harness that cannot land from a second
/// worktree.
#[test]
fn a_caller_with_a_fallback_runs_serially_where_the_mode_is_unavailable() {
    let or_serial = |f: &Fixture, provider: Option<&str>| {
        f.resolve_as(
            &BranchSessionType::Commit,
            Some(CommitMode::Independent),
            provider,
            UnavailableMode::RunSerially,
        )
        .unwrap()
    };

    let remote = remote_fixture();
    let resolved = or_serial(&remote, Some("claude"));
    assert_eq!(resolved.mode, CommitMode::Serial);
    assert_eq!(
        resolved.serial_fallback_reason.as_deref(),
        independent_mode_refusal(&remote.branch)
    );
    // The provider is the caller's, as for any serial start.
    assert_eq!(resolved.provider.as_deref(), Some("claude"));

    let local = fixture();
    let resolved = or_serial(&local, Some("amp"));
    assert_eq!(resolved.mode, CommitMode::Serial);
    assert_eq!(resolved.provider.as_deref(), Some("amp"));
    let reason = resolved.serial_fallback_reason.expect("a reason");
    assert!(
        reason.contains("not available with the `amp` agent"),
        "{reason}"
    );

    // A fallback that looked up the agent does not pin it on a serial row:
    // a serial session without a provider is left to pick its own.
    let unsupported_default = resolve_commit_mode_with(
        &local.store,
        &local.branch.id,
        &BranchSessionType::Commit,
        Some(CommitMode::Independent),
        None,
        UnavailableMode::RunSerially,
        || Some("pi".to_string()),
    )
    .unwrap();
    assert_eq!(unsupported_default.mode, CommitMode::Serial);
    assert_eq!(unsupported_default.provider, None);
    assert!(unsupported_default.serial_fallback_reason.is_some());

    // Where the mode is available there is nothing to fall back from.
    let resolved = or_serial(&local, Some("claude"));
    assert_eq!(resolved.mode, CommitMode::Independent);
    assert_eq!(resolved.serial_fallback_reason, None);
}

/// Asking a note or a review to run in parallel is a mistake in the
/// request, not something about the branch, so it is an error for a caller
/// with a fallback too.
#[test]
fn a_note_or_a_review_is_refused_even_with_a_fallback() {
    let f = fixture();
    for session_type in [BranchSessionType::Note, BranchSessionType::Review] {
        for unavailable in [UnavailableMode::Refuse, UnavailableMode::RunSerially] {
            let error = f
                .resolve_as(
                    &session_type,
                    Some(CommitMode::Independent),
                    Some("claude"),
                    unavailable,
                )
                .unwrap_err();
            assert_eq!(error, "Only a commit session can run in parallel");
        }
    }
}

/// The async entry the fallback callers use answers a serial request
/// without leaving the runtime, and an independent one with the same
/// decision as the function it wraps.
#[tokio::test]
async fn the_fallback_entry_resolves_both_requests() {
    let remote = remote_fixture();
    let resolved = resolve_commit_mode_or_serial(
        Arc::clone(&remote.store),
        remote.branch.id.clone(),
        BranchSessionType::Commit,
        Some(CommitMode::Independent),
        Some("claude".to_string()),
    )
    .await
    .unwrap();
    assert_eq!(resolved.mode, CommitMode::Serial);
    assert_eq!(
        resolved.serial_fallback_reason.as_deref(),
        independent_mode_refusal(&remote.branch)
    );

    let local = fixture();
    let resolved = resolve_commit_mode_or_serial(
        Arc::clone(&local.store),
        local.branch.id.clone(),
        BranchSessionType::Commit,
        Some(CommitMode::Independent),
        Some("claude".to_string()),
    )
    .await
    .unwrap();
    assert_eq!(resolved.mode, CommitMode::Independent);
    assert_eq!(resolved.provider.as_deref(), Some("claude"));

    let resolved = resolve_commit_mode_or_serial(
        Arc::clone(&local.store),
        "no-such-branch".to_string(),
        BranchSessionType::Note,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        resolved,
        ResolvedCommitMode {
            mode: CommitMode::Serial,
            provider: None,
            serial_fallback_reason: None,
        }
    );
}

// ---------------------------------------------------------------------------
// The entry points
// ---------------------------------------------------------------------------

fn queue_only(
    f: &Fixture,
    session_type: BranchSessionType,
    commit_mode: Option<CommitMode>,
    provider: Option<&str>,
) -> Result<BranchSessionResponse, String> {
    queue_branch_session_for_store(
        Arc::clone(&f.store),
        None,
        f.branch.id.clone(),
        "make the change".to_string(),
        session_type,
        commit_mode,
        provider.map(str::to_string),
        None,
        None,
        None,
    )
}

/// The queue-only entry, which is what the `queue_branch_session` command
/// and its dispatcher arm run: asked for the independent mode it writes an
/// implementing row with its pending commit, on the provider it checked.
#[test]
fn the_queue_entry_writes_an_implementing_row_for_the_independent_mode() {
    let f = fixture();
    let response = queue_only(
        &f,
        BranchSessionType::Commit,
        Some(CommitMode::Independent),
        Some("claude"),
    )
    .unwrap();
    assert_eq!(response.session_status, BranchSessionLaunchStatus::Queued);
    assert_eq!(response.serial_fallback_reason, None);

    let session = f.session(&response.session_id);
    assert_eq!(session.status, SessionStatus::Queued);
    assert_eq!(
        session.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert_eq!(session.provider.as_deref(), Some("claude"));
    let commit = f
        .store
        .get_commit_by_session(&session.id)
        .unwrap()
        .expect("a pending commit");
    assert_eq!(commit.id, response.artifact_id);

    // Without the mode the same call writes the serial row it always did.
    let response = queue_only(&f, BranchSessionType::Commit, None, None).unwrap();
    let session = f.session(&response.session_id);
    assert_eq!(session.independent_phase, None);
    assert_eq!(session.provider, None);
}

/// The app's own entry points refuse the mode where it cannot run, and
/// write nothing: a note, a review, a remote branch and a harness that
/// cannot land from a second worktree.
#[test]
fn the_app_entry_points_refuse_the_mode_where_it_cannot_run() {
    let f = fixture();
    let independent = Some(CommitMode::Independent);
    for session_type in [BranchSessionType::Note, BranchSessionType::Review] {
        let error = queue_only(&f, session_type, independent, Some("claude")).unwrap_err();
        assert_eq!(error, "Only a commit session can run in parallel");
    }
    let error = queue_only(&f, BranchSessionType::Commit, independent, Some("amp")).unwrap_err();
    assert!(
        error.contains("not available with the `amp` agent"),
        "{error}"
    );
    assert!(f
        .store
        .get_queued_sessions_for_branch(&f.branch.id)
        .unwrap()
        .is_empty());

    let remote = remote_fixture();
    let error = queue_only(
        &remote,
        BranchSessionType::Commit,
        independent,
        Some("claude"),
    )
    .unwrap_err();
    assert_eq!(
        Some(error.as_str()),
        independent_mode_refusal(&remote.branch)
    );
    assert!(remote
        .store
        .get_queued_sessions_for_branch(&remote.branch.id)
        .unwrap()
        .is_empty());
}

/// Both store-level entries resolve the mode through the refusing path and
/// before they insert, and the start entry does it off the async runtime:
/// an independent start without a provider looks for the installed agents.
#[test]
fn both_entries_resolve_the_mode_before_they_insert() {
    let source = include_str!("../../session_commands.rs");

    let shared = function_body(source, "fn resolve_branch_session_mode_and_provider(");
    assert!(shared.contains("independent::resolve_commit_mode("));
    assert!(shared.contains("independent::UnavailableMode::Refuse"));
    // The mode first: it can fill in the provider the rest then uses.
    assert!(
        shared.find("independent::resolve_commit_mode(").unwrap()
            < shared.find("resolve_branch_session_provider(").unwrap()
    );

    let start = function_body(
        source,
        "pub async fn start_or_queue_branch_session_for_store(",
    );
    let resolved = start
        .find("resolve_branch_session_mode_and_provider(")
        .expect("the start resolves its mode");
    assert!(start.find("spawn_blocking(").unwrap() < resolved);
    assert!(resolved < start.find("insert_queued_branch_session(").unwrap());
    assert!(resolved < start.find("insert_running_branch_session(").unwrap());

    let queue = function_body(source, "pub fn queue_branch_session_for_store(");
    assert!(
        queue
            .find("resolve_branch_session_mode_and_provider(")
            .unwrap()
            < queue.find("insert_queued_branch_session(").unwrap()
    );
}

/// A row queued by a caller that does not start it would wait for a kick
/// that has no reason to come: an independent row waits for nothing but a
/// parallel slot. So the queue entry kicks the branch for one, after the
/// launch lock is released, and only for one.
#[test]
fn the_queue_entry_kicks_the_branch_for_an_independent_row() {
    let source = include_str!("../../session_commands.rs");
    let queue = function_body(source, "pub fn queue_branch_session_for_store(");
    let inserted = queue.find("insert_queued_branch_session(").unwrap();
    let guarded = queue
        .find("if commit_mode == CommitMode::Independent {")
        .expect("the kick is for an independent row only");
    let kicked = queue
        .find("crate::session_queue::KickSource::IndependentQueued")
        .expect("the queue entry kicks the branch");
    assert!(inserted < guarded && guarded < kicked);
    // The insert's block, which holds the launch lock, has closed by then.
    let lock_released = queue[inserted..].find("\n    };\n").unwrap() + inserted;
    assert!(lock_released < guarded);
}

/// The three Tauri commands take the mode and hand it on, so the app's
/// frontend only has to send it.
#[test]
fn the_tauri_commands_accept_and_pass_the_commit_mode() {
    let source = include_str!("../../session_commands.rs");
    for command in [
        "pub async fn start_branch_session(",
        "pub async fn start_or_queue_branch_session(",
        "pub async fn queue_branch_session(",
    ] {
        let body = function_body(source, command);
        assert!(
            body.contains("    commit_mode: Option<CommitMode>,\n"),
            "{command} should take `commit_mode`"
        );
        assert!(
            body.contains("        commit_mode,\n"),
            "{command} should pass `commit_mode` on"
        );
        // The argument the frontend sends is `commitMode`.
        let attributes = &source[..source.find(command).unwrap()];
        let attributes = &attributes[attributes.rfind("\n}\n").unwrap()..];
        assert!(
            attributes.contains("#[tauri::command(rename_all = \"camelCase\")]"),
            "{command} should take camelCase arguments"
        );
    }
}

/// The response always says which mode the session runs in, in the
/// spelling the `commitMode` argument takes. `stagedctl` reads a response
/// without it as an app that ignored the argument, so the field is never
/// left off. The fallback reason is on the wire only when there is one.
#[test]
fn the_start_response_always_carries_the_mode_and_a_reason_only_when_there_is_one() {
    let response = |commit_mode, serial_fallback_reason: Option<&str>| BranchSessionResponse {
        session_id: "s1".to_string(),
        artifact_id: "c1".to_string(),
        session_status: BranchSessionLaunchStatus::Running,
        commit_mode,
        serial_fallback_reason: serial_fallback_reason.map(str::to_string),
    };
    assert_eq!(
        serde_json::to_value(response(CommitMode::Serial, None)).unwrap(),
        serde_json::json!({
            "sessionId": "s1",
            "artifactId": "c1",
            "sessionStatus": "running",
            "commitMode": "serial",
        })
    );
    assert_eq!(
        serde_json::to_value(response(CommitMode::Independent, None)).unwrap(),
        serde_json::json!({
            "sessionId": "s1",
            "artifactId": "c1",
            "sessionStatus": "running",
            "commitMode": "independent",
        })
    );
    let fallback = serde_json::to_value(response(CommitMode::Serial, Some("why"))).unwrap();
    assert_eq!(fallback["commitMode"], "serial");
    assert_eq!(fallback["serialFallbackReason"], "why");
}

/// The start answers with the mode the row was inserted in.
#[test]
fn a_start_answers_with_the_mode_of_the_row_it_inserted() {
    let f = fixture();
    for mode in [CommitMode::Serial, CommitMode::Independent] {
        let response = insert_queued_branch_session(
            &f.store,
            None,
            &f.branch.id,
            "make the change",
            &BranchSessionType::Commit,
            mode,
            None,
            &[],
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(response.commit_mode, mode);
        let row = f.session(&response.session_id);
        assert_eq!(
            row.independent_phase.is_some(),
            mode == CommitMode::Independent
        );
    }
}

/// The mode is spelled the way the tool arguments spell it, both ways.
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
    for mode in [CommitMode::Serial, CommitMode::Independent] {
        assert_eq!(
            serde_json::from_value::<CommitMode>(serde_json::json!(mode.as_str())).unwrap(),
            mode
        );
    }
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
            None,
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
/// actions run, and after the row has been read again: on the row that is
/// still this start's, where the start then goes on, or on one a Stop
/// ended in the meantime, where it does not.
#[test]
fn the_base_is_recorded_before_anything_runs_in_the_side_worktree() {
    let source = include_str!("../independent.rs");

    let prepare = function_body(source, "async fn prepare_side_worktree(");
    let made = prepare.find("make_side_worktree(").expect("the worktree");
    let prerun = prepare
        .find("run_prerun_actions_in_independent_worktree(")
        .expect("the prerun actions");
    assert!(made < prerun);
    // A start that is not going on runs nothing in the worktree.
    assert!(prepare[made..prerun].contains("return Ok(None);"));

    let make = function_body(source, "async fn make_side_worktree(");
    let at = |needle: &str| make.find(needle).unwrap_or_else(|| panic!("{needle}"));
    let created = at("create_independent_worktree(");
    let owned = at("branch_session_start_still_owned(store, session_id, start_agent_id)?");
    let stopped = at("row.agent_id.as_deref() == Some(start_agent_id)");
    let not_going_on = at("return Ok(None);");
    let base = make
        .rfind(".set_session_independent_base_sha(")
        .expect("the base");
    assert!(created < owned && owned < stopped && stopped < not_going_on && not_going_on < base);
    // The stopped row's base is the only write between the check and the
    // way out, and it is the same commit.
    assert_eq!(
        make[owned..not_going_on]
            .matches(".set_session_independent_base_sha(session_id, &created.base_sha)")
            .count(),
        1
    );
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
    // A directory with no base is a worktree that was still being made
    // when the session stopped: not ready, and not gone for good.
    let unready =
        missing_side_worktree_refusal(&stopped_implementation(&there, None, None)).unwrap();
    assert!(unready.contains("still being prepared"), "{unready}");
    assert!(unready.contains("try again in a moment"), "{unready}");
    // An implementation stopped while it still waited on the queue was
    // never claimed, so its row names no directory. It is told it has no
    // worktree, without an empty pair of brackets where the path would be.
    let never_claimed =
        missing_side_worktree_refusal(&stopped_implementation(Path::new(""), None, None)).unwrap();
    assert_eq!(
        never_claimed,
        "the session's private worktree was never created, so it has nothing to continue \
         from; start a new session instead"
    );
    // Whatever such a row says of a base, no text has the empty path.
    let no_path =
        missing_side_worktree_refusal(&stopped_implementation(Path::new(""), Some(BASE), None))
            .unwrap();
    assert!(
        no_path.contains("private worktree is gone, and"),
        "{no_path}"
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
