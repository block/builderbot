//! Tests for `start_repo_session`'s `commit_mode`: what is refused, what
//! falls back to serial and what the result says about it, the row the
//! queue is given, and the phase `wait_for_repo_session` reports.
//!
//! The tool itself holds a concrete app handle and cannot be driven under
//! the mock runtime, so these exercise the pieces it is made of, with the
//! store it would use, and pin the order it calls them in on its source.

use std::path::Path;
use std::sync::Arc;

use serde_json::json;

use super::super::{
    build_repo_session_stub, ProjectToolsHandler, RepoArtifactKind, RepoSessionHandle,
    StartRepoSessionParams,
};
use super::*;
use crate::session_commands::independent_mode_refusal;
use crate::store::{
    Branch, Commit, IndependentPhase, MessageRole, Project, ProjectLocation, Session,
    SessionStatus, Workdir, WorkspaceStatus,
};

fn local_branch() -> (Arc<Store>, Branch) {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let workdir = Workdir::new(
        &branch.project_id,
        "/tmp/staged-mcp-commit-mode-test-worktree",
    )
    .with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();
    (store, branch)
}

fn remote_branch() -> (Arc<Store>, Branch) {
    let store = Arc::new(Store::in_memory().unwrap());
    let mut project = Project::new("owner/repo");
    project.location = ProjectLocation::Remote;
    store.create_project(&project).unwrap();
    let mut branch = Branch::new_remote(&project.id, "feature", "main", "workspace");
    branch.workspace_status = Some(WorkspaceStatus::Running);
    store.create_branch(&branch).unwrap();
    (store, branch)
}

fn params(arguments: serde_json::Value) -> StartRepoSessionParams {
    serde_json::from_value(arguments).expect("start_repo_session arguments")
}

fn start_result() -> serde_json::Value {
    json!({
        "repo_session_id": "repo_session_x",
        "state": "queued",
        "message": "Repo session enqueued.",
    })
}

// ---------------------------------------------------------------------------
// The parameter
// ---------------------------------------------------------------------------

/// `commit_mode` is optional, spelled in snake case, and a call without it
/// asks for nothing.
#[test]
fn commit_mode_is_an_optional_snake_case_parameter() {
    let base = json!({"repo": "owner/repo", "instructions": "x", "expected_outcome": "commit"});
    assert_eq!(params(base.clone()).commit_mode, None);

    for (value, expected) in [
        ("serial", RepoSessionCommitMode::Serial),
        ("independent", RepoSessionCommitMode::Independent),
    ] {
        let mut arguments = base.clone();
        arguments["commit_mode"] = json!(value);
        assert_eq!(params(arguments).commit_mode, Some(expected));
    }

    let mut arguments = base;
    arguments["commit_mode"] = json!("parallel");
    assert!(serde_json::from_value::<StartRepoSessionParams>(arguments).is_err());
}

/// The schema the agent is given names both modes and says when to use
/// the independent one, when not to, and what happens where it cannot run.
#[test]
fn the_schema_explains_when_to_use_the_independent_mode() {
    let router = ProjectToolsHandler::tool_router();
    let schema = &router
        .get("start_repo_session")
        .expect("start tool")
        .input_schema;
    let schema_text = serde_json::to_string(schema).unwrap();
    assert!(schema_text.contains("\"serial\""), "{schema_text}");
    assert!(schema_text.contains("\"independent\""), "{schema_text}");
    let required = schema
        .get("required")
        .and_then(|required| required.as_array())
        .expect("required list");
    assert!(
        !required.iter().any(|field| field == "commit_mode"),
        "commit_mode must stay optional: {required:?}"
    );

    let description = schema
        .get("properties")
        .and_then(|properties| properties.get("commit_mode"))
        .and_then(|field| field.get("description"))
        .and_then(|description| description.as_str())
        .expect("commit_mode description");
    for phrase in [
        "Omit it for the default",
        "in the order started",
        "private worktree",
        "does not depend on other unfinished work in that repository",
        "unlikely to touch the same files",
        "should wait for that session or stay serial",
        "Only valid with `expected_outcome: \"commit\"`",
        "runs serially and the result says so",
    ] {
        assert!(
            description.contains(phrase),
            "missing {phrase:?}: {description}"
        );
    }
}

/// Only a commit session has commits to land: asking a note or a review to
/// run independent is refused, in words that say what to change.
#[test]
fn independent_is_rejected_for_notes_and_reviews() {
    for outcome in [
        RepoSessionOutcome::NoteInRepo,
        RepoSessionOutcome::ChildNote,
        RepoSessionOutcome::CodeReview,
    ] {
        let error =
            requested_commit_mode(&outcome, Some(RepoSessionCommitMode::Independent)).unwrap_err();
        assert!(error.starts_with("Error:"), "{error}");
        assert!(
            error.contains("only valid with `expected_outcome: \"commit\"`"),
            "{error}"
        );
        assert!(
            error.contains("Call again without `commit_mode`"),
            "{error}"
        );

        // Serial is what they run as anyway, so spelling it out is not an
        // error.
        assert_eq!(
            requested_commit_mode(&outcome, Some(RepoSessionCommitMode::Serial)),
            Ok(Some(CommitMode::Serial))
        );
        assert_eq!(requested_commit_mode(&outcome, None), Ok(None));
    }

    assert_eq!(
        requested_commit_mode(
            &RepoSessionOutcome::Commit,
            Some(RepoSessionCommitMode::Independent)
        ),
        Ok(Some(CommitMode::Independent))
    );
}

/// The refusal comes before the repository is looked up or any row is
/// written, and the mode is resolved before the session stub is built.
///
/// The tool writes its rows through `create_repo_session_rows`, on the
/// blocking pool, so the order is read across the two functions: the tool
/// calls the helper after the mode is resolved and writes no row itself,
/// and the helper is where the stub is built and stored. Whitespace is taken
/// out of both sides of every search, so it does not matter where rustfmt
/// breaks a call chain.
#[test]
fn the_tool_checks_the_mode_before_it_creates_anything() {
    let source = include_str!("../../project_mcp.rs");
    let squeeze = |text: &str| text.split_whitespace().collect::<String>();
    let between = |from: &str, to: &str| {
        let rest = &source[source.find(from).unwrap_or_else(|| panic!("no {from}"))..];
        squeeze(&rest[..rest.find(to).unwrap_or_else(|| panic!("no {to}"))])
    };
    let tool = between(
        "async fn start_repo_session(",
        "async fn wait_for_repo_session(",
    );
    let rows = between(
        "fn create_repo_session_rows(",
        "fn cancel_repo_session_now(",
    );
    let position_in = |body: &str, name: &str, needle: &str| {
        body.find(&squeeze(needle))
            .unwrap_or_else(|| panic!("{name} should contain {needle}"))
    };
    let position = |needle: &str| position_in(&tool, "start_repo_session", needle);

    // The refusal is the first thing the tool does that can wait or reach
    // the store.
    let validated = position("commit_mode::requested_commit_mode(");
    assert!(validated < position(".await"));
    assert!(validated < position("self.blocking("));
    assert!(validated < position("handler.resolve_repo_target("));

    // The rows are written once, after the mode is resolved, and only by the
    // helper: no row is built or stored in the tool's own body.
    let resolved = position("commit_mode::resolve(");
    let created = position("handler.create_repo_session_rows(");
    assert!(validated < resolved && resolved < created);
    assert_eq!(tool.matches("create_repo_session_rows(").count(), 1);
    for write in [
        "build_repo_session_stub(",
        "build_repo_note_stub(",
        "Commit::new_pending(",
        "Review::new(",
        ".create_session(",
        ".create_note(",
        ".create_commit(",
        ".create_review(",
    ] {
        assert!(
            !tool.contains(write),
            "start_repo_session should leave {write} to create_repo_session_rows"
        );
        // The names are the ones the helper writes with, so the check above
        // is not passing on a spelling that is used nowhere.
        assert!(
            rows.contains(write),
            "create_repo_session_rows should contain {write}"
        );
    }
    let stub = position_in(
        &rows,
        "create_repo_session_rows",
        "build_repo_session_stub(",
    );
    let stored = position_in(
        &rows,
        "create_repo_session_rows",
        "self.store.create_session(&session)",
    );
    assert!(stub < stored);
    for later in [".create_note(", ".create_commit(", ".create_review("] {
        assert!(stored < position_in(&rows, "create_repo_session_rows", later));
    }

    // The row carries the mode that was resolved and the provider checked
    // for it, and the result is told about both what was asked and what ran.
    let handed_over = position("(commit_mode.provider.clone(), commit_mode.mode)");
    assert!(resolved < handed_over && handed_over < created);
    assert!(tool.contains(&squeeze(
        "let (row_provider, row_commit_mode) = (commit_mode.provider.clone(), commit_mode.mode);"
    )));
    assert!(tool[created..].contains("row_provider.as_deref(),"));
    assert!(tool[created..].contains("row_commit_mode,"));
    assert!(rows.contains("session_provider:Option<&str>,"));
    assert!(rows.contains("commit_mode:CommitMode,"));
    assert!(rows[stub..stored].contains("session_provider,"));
    assert!(rows[stub..stored].contains("commit_mode,"));
    assert!(tool.contains(&squeeze(
        "commit_mode::describe_in_start_result(&mut result, requested_commit_mode, &commit_mode)"
    )));
}

// ---------------------------------------------------------------------------
// The row
// ---------------------------------------------------------------------------

/// An independent call queues a row in the implementing phase, which is
/// what the branch's queue starts beside its other work; a serial one has
/// no phase.
#[test]
fn the_stub_row_carries_the_phase_of_its_mode() {
    let (store, branch) = local_branch();
    let parent = Session::new_running("plan the work", Path::new("/tmp"));
    store.create_session(&parent).unwrap();

    let stub = |mode| {
        let session = build_repo_session_stub(
            "make the change",
            &branch.id,
            &parent.id,
            Some("claude"),
            None,
            mode,
        );
        store.create_session(&session).unwrap();
        store.get_session(&session.id).unwrap().unwrap()
    };

    let independent = stub(CommitMode::Independent);
    assert_eq!(independent.status, SessionStatus::Queued);
    assert_eq!(
        independent.independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert_eq!(independent.independent_base_sha, None);
    assert_eq!(independent.provider.as_deref(), Some("claude"));
    assert_eq!(
        independent.parent_session_id.as_deref(),
        Some(parent.id.as_str())
    );

    let serial = stub(CommitMode::Serial);
    assert_eq!(serial.status, SessionStatus::Queued);
    assert_eq!(serial.independent_phase, None);
}

/// The queue reads an MCP-queued independent row the way it reads one the
/// app queued: as an implementation that needs a parallel slot, not the
/// branch's worktree.
#[test]
fn the_queue_starts_an_independent_stub_beside_the_branchs_own_work() {
    let (store, branch) = local_branch();
    let parent = Session::new_running("plan the work", Path::new("/tmp"));
    store.create_session(&parent).unwrap();
    // A serial commit session at work in the branch's own worktree.
    let running = Session::new_running("commit", Path::new("/tmp")).with_branch(&branch.id);
    store.create_session(&running).unwrap();
    store
        .create_commit(&Commit::new_pending(&branch.id).with_session(&running.id))
        .unwrap();

    let queue = |mode| {
        let session = build_repo_session_stub(
            "make the change",
            &branch.id,
            &parent.id,
            Some("claude"),
            None,
            mode,
        );
        store.create_session(&session).unwrap();
        store
            .create_commit(&Commit::new_pending(&branch.id).with_session(&session.id))
            .unwrap();
        session.id
    };
    let serial = queue(CommitMode::Serial);
    let independent = queue(CommitMode::Independent);

    // What a kick's drain claims: the independent row, though it was
    // queued last, and not the serial one, which waits for the worktree.
    let claimed =
        crate::session_commands::claim_startable_queued_sessions(&store, &branch.id).unwrap();
    assert_eq!(claimed, vec![independent.clone()]);
    let row = |id: &str| store.get_session(id).unwrap().unwrap();
    assert_eq!(row(&independent).status, SessionStatus::Running);
    assert_eq!(
        row(&independent).independent_phase,
        Some(IndependentPhase::Implementing)
    );
    assert_eq!(row(&serial).status, SessionStatus::Queued);
}

// ---------------------------------------------------------------------------
// The serial fallback
// ---------------------------------------------------------------------------

/// A remote workspace has nowhere to implement beside the branch: the
/// session is queued serial, and the result says so and why.
#[tokio::test]
async fn a_remote_branch_runs_the_session_serially_and_says_so() {
    let (store, branch) = remote_branch();
    let requested = Some(CommitMode::Independent);
    let resolved = resolve(&store, &branch.id, requested, Some("claude".to_string()))
        .await
        .unwrap();
    assert_eq!(resolved.mode, CommitMode::Serial);
    assert_eq!(resolved.provider.as_deref(), Some("claude"));
    let reason = independent_mode_refusal(&branch).expect("a remote branch is refused");
    assert_eq!(resolved.serial_fallback_reason.as_deref(), Some(reason));

    let mut result = start_result();
    describe_in_start_result(&mut result, requested, &resolved);
    assert_eq!(result["commit_mode"], "serial");
    let note = result["commit_mode_note"].as_str().expect("a note");
    assert!(note.starts_with(reason), "{note}");
    assert!(note.contains("so this session runs serially"), "{note}");
    // The agent reads `message` first, so it is told there too, after the
    // instruction to wait.
    let message = result["message"].as_str().unwrap();
    assert!(message.starts_with("Repo session enqueued. "), "{message}");
    assert!(message.ends_with(note), "{message}");
    // Still a started session: the handle and the state are untouched.
    assert_eq!(result["state"], "queued");
    assert_eq!(result["repo_session_id"], "repo_session_x");
}

/// A harness that has not been seen to land commits from a second worktree
/// gets the same fallback, naming the agent.
#[tokio::test]
async fn an_unsupported_harness_runs_the_session_serially_and_says_so() {
    let (store, branch) = local_branch();
    let requested = Some(CommitMode::Independent);
    let resolved = resolve(&store, &branch.id, requested, Some("amp".to_string()))
        .await
        .unwrap();
    assert_eq!(resolved.mode, CommitMode::Serial);
    assert_eq!(resolved.provider.as_deref(), Some("amp"));

    let mut result = start_result();
    describe_in_start_result(&mut result, requested, &resolved);
    assert_eq!(result["commit_mode"], "serial");
    let note = result["commit_mode_note"].as_str().expect("a note");
    assert!(
        note.contains("not available with the `amp` agent, so this session runs serially"),
        "{note}"
    );
}

/// Where the mode is available the result confirms it and tells the agent
/// what it will see while it waits.
#[tokio::test]
async fn a_supported_local_branch_runs_independent_and_says_so() {
    let (store, branch) = local_branch();
    let requested = Some(CommitMode::Independent);
    for provider in ["claude", "codex", "goose"] {
        let resolved = resolve(&store, &branch.id, requested, Some(provider.to_string()))
            .await
            .unwrap();
        assert_eq!(resolved.mode, CommitMode::Independent, "{provider}");
        assert_eq!(resolved.provider.as_deref(), Some(provider));
        assert_eq!(resolved.serial_fallback_reason, None);

        let mut result = start_result();
        describe_in_start_result(&mut result, requested, &resolved);
        assert_eq!(result["commit_mode"], "independent");
        assert!(result.get("commit_mode_note").is_none());
        let message = result["message"].as_str().unwrap();
        assert!(message.contains("reports `queued` again"), "{message}");
        assert!(message.contains("`phase`"), "{message}");
    }
}

/// A call that did not ask for the independent mode gets the result it
/// always got, and the provider it would have been queued with, none
/// included.
#[tokio::test]
async fn a_call_without_the_mode_is_left_as_it_was() {
    let (store, branch) = remote_branch();
    for requested in [None, Some(CommitMode::Serial)] {
        for provider in [None, Some("amp".to_string())] {
            let resolved = resolve(&store, &branch.id, requested, provider.clone())
                .await
                .unwrap();
            assert_eq!(resolved.mode, CommitMode::Serial);
            assert_eq!(resolved.provider, provider);
            assert_eq!(resolved.serial_fallback_reason, None);

            let mut result = start_result();
            describe_in_start_result(&mut result, requested, &resolved);
            assert_eq!(result, start_result());
        }
    }
}

// ---------------------------------------------------------------------------
// The phase in the wait result
// ---------------------------------------------------------------------------

/// `wait_for_repo_session` reports an independent session's phase beside
/// its state, through every step of its life: the state alone repeats.
#[test]
fn the_wait_result_reports_an_independent_sessions_phase() {
    let (store, branch) = local_branch();
    let session = Session::new_queued("make the change")
        .with_branch(&branch.id)
        .with_provider("claude")
        .as_independent();
    store.create_session(&session).unwrap();
    let commit = Commit::new_pending(&branch.id).with_session(&session.id);
    store.create_commit(&commit).unwrap();
    let handle = RepoSessionHandle {
        session_id: session.id.clone(),
        artifact_kind: RepoArtifactKind::Commit,
        artifact_id: commit.id.clone(),
    };
    let state_and_phase = || {
        let payload =
            ProjectToolsHandler::repo_session_payload(&store, "repo-session", &handle).unwrap();
        (
            payload["state"].as_str().unwrap().to_string(),
            payload["phase"].as_str().map(str::to_string),
        )
    };
    let phase = |phase: &str| Some(phase.to_string());

    // Waiting for a parallel slot.
    assert_eq!(state_and_phase(), ("queued".into(), phase("implementing")));

    // Implementing in its side worktree.
    assert!(store.transition_queued_to_running(&session.id).unwrap());
    assert_eq!(state_and_phase(), ("running".into(), phase("implementing")));

    // Implemented: back on the queue, which is the `queued` a caller would
    // otherwise read as "has not started".
    assert!(store
        .park_independent_session_for_integration(&session.id)
        .unwrap());
    assert_eq!(
        state_and_phase(),
        ("queued".into(), phase("awaiting_integration"))
    );

    // Its turn to land.
    assert!(store
        .claim_independent_session_for_integration(&session.id)
        .unwrap());
    assert_eq!(state_and_phase(), ("running".into(), phase("integrating")));

    // Landed.
    assert!(store
        .mark_independent_session_integrated(&session.id)
        .unwrap());
    assert!(store
        .transition_from_running(&session.id, SessionStatus::Completed, None, None)
        .unwrap());
    assert_eq!(state_and_phase(), ("completed".into(), phase("integrated")));
}

/// A serial session has no phase, and its payload has no `phase` key.
#[test]
fn the_wait_result_of_a_serial_session_has_no_phase() {
    let (store, branch) = local_branch();
    let session = Session::new_queued("make the change").with_branch(&branch.id);
    store.create_session(&session).unwrap();
    let handle = RepoSessionHandle {
        session_id: session.id.clone(),
        artifact_kind: RepoArtifactKind::Commit,
        artifact_id: "commit-artifact".to_string(),
    };
    let payload =
        ProjectToolsHandler::repo_session_payload(&store, "repo-session", &handle).unwrap();
    assert_eq!(payload["state"], "queued");
    assert!(payload.get("phase").is_none(), "{payload}");
}

// ---------------------------------------------------------------------------
// The output in the wait result
// ---------------------------------------------------------------------------

/// An independent commit session that has ended, with what its agent said
/// last, and the handle a caller waits on it with.
fn ended_session_with_a_summary(
    store: &Store,
    branch: &Branch,
    status: SessionStatus,
) -> (Session, RepoSessionHandle) {
    let session = Session::new_running("make the change", Path::new("/tmp/side"))
        .with_branch(&branch.id)
        .with_provider("claude")
        .as_independent();
    store.create_session(&session).unwrap();
    let commit = Commit::new_pending(&branch.id).with_session(&session.id);
    store.create_commit(&commit).unwrap();
    store
        .add_session_message(&session.id, MessageRole::User, "make the change")
        .unwrap();
    store
        .add_session_message(
            &session.id,
            MessageRole::Assistant,
            "Added the cache and its tests.",
        )
        .unwrap();
    assert!(store
        .transition_from_running(&session.id, status, Some("the landing failed"), None)
        .unwrap());
    let handle = RepoSessionHandle {
        session_id: session.id.clone(),
        artifact_kind: RepoArtifactKind::Commit,
        artifact_id: commit.id.clone(),
    };
    (session, handle)
}

fn output(store: &Store, handle: &RepoSessionHandle) -> String {
    let payload = ProjectToolsHandler::repo_session_payload(store, "repo-session", handle).unwrap();
    payload["output"].as_str().expect("an output").to_string()
}

/// A finished session's `output` is the last thing its agent said. Staged
/// writes notes of its own into the transcript in the agent's role: where
/// it kept work while landing the session's commits, written after the
/// agent's last message, or with no agent turn at all in a landing that
/// needed none. The coordinator asked for the session's result, and still
/// gets the agent's summary, for a landing that completed and for one that
/// failed.
#[test]
fn the_wait_result_s_output_is_the_agents_last_message_not_a_note_from_staged() {
    let (store, branch) = local_branch();
    for status in [SessionStatus::Completed, SessionStatus::Error] {
        let (session, handle) = ended_session_with_a_summary(&store, &branch, status.clone());
        assert_eq!(output(&store, &handle), "Added the cache and its tests.");

        // As `integration::settle::note_kept_work` writes it.
        store
            .add_authored_session_message_once(
                &session.id,
                MessageRole::Assistant,
                "A note from Staged, not from the agent, about work it kept while landing \
                 this session's commits.",
                crate::agent::writer::KEPT_WORK_NOTE_EVENT,
            )
            .unwrap()
            .expect("the note is written");
        // And the other row Staged authors.
        store
            .add_authored_session_message(
                &session.id,
                MessageRole::Assistant,
                "The model option fell back to the default.",
                crate::agent::writer::CONFIG_OPTION_FALLBACK_EVENT,
            )
            .unwrap();

        assert_eq!(
            output(&store, &handle),
            "Added the cache and its tests.",
            "{status:?}"
        );
    }
}

/// A session whose transcript holds nothing from its agent has no output:
/// a note from Staged does not stand in for one.
#[test]
fn a_note_from_staged_alone_is_not_an_output() {
    let (store, branch) = local_branch();
    let session = Session::new_running("make the change", Path::new("/tmp/side"))
        .with_branch(&branch.id)
        .as_independent();
    store.create_session(&session).unwrap();
    store
        .add_authored_session_message_once(
            &session.id,
            MessageRole::Assistant,
            "A note from Staged, not from the agent.",
            crate::agent::writer::KEPT_WORK_NOTE_EVENT,
        )
        .unwrap();
    assert!(store
        .transition_from_running(&session.id, SessionStatus::Error, Some("failed"), None)
        .unwrap());
    let handle = RepoSessionHandle {
        session_id: session.id.clone(),
        artifact_kind: RepoArtifactKind::Commit,
        artifact_id: "commit-artifact".to_string(),
    };

    assert_eq!(output(&store, &handle), "");
}

// ---------------------------------------------------------------------------
// The tool descriptions
// ---------------------------------------------------------------------------

#[test]
fn the_tool_descriptions_explain_the_independent_mode() {
    let router = ProjectToolsHandler::tool_router();
    let description = |name: &str| {
        router
            .get(name)
            .and_then(|tool| tool.description.as_deref())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| panic!("{name} description"))
    };

    let start = description("start_repo_session");
    assert!(start.contains("run one at a time, in the order started"));
    assert!(start.contains("`commit_mode: \"independent\"`"));
    assert!(start.contains("land its commits in start order"));

    // A parent that reads `queued` after `running` must know the session
    // has not gone backwards, and when it is really finished.
    let wait = description("wait_for_repo_session");
    assert!(wait.contains("An independent commit session reports its phase"));
    assert!(wait.contains("is queued twice"));
    assert!(wait.contains("`awaiting_integration`"));
    assert!(wait.contains("completed in the `integrated` phase"));
    assert!(wait.contains("made no commit"));

    // A message for a session waiting to land is kept, where any other
    // queued session refuses one.
    let cont = description("continue_repo_session");
    assert!(cont.contains("has not started yet cannot take a message"));
    assert!(cont.contains(
        "An independent commit session that has implemented and has yet to land its commits \
         is different"
    ));
    assert!(cont.contains("goes with the request to land"));
    assert!(cont.contains("goes back on the queue to land again"));
}
