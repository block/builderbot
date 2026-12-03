use std::path::Path;
use std::time::Duration;

use serde_json::json;

use super::*;
use crate::store::{Branch, Project, Session, SessionStatus};

const PROMPT_ERROR: &str = "ACP authentication is required to run the prompt. Sign this \
     agent in, then retry.";

/// What the row of a run shows whose agent answered `session/load` with
/// `auth_required`: the driver's sentence, as the runner stores it.
const LOAD_REFUSED: &str =
    "ACP authentication is required to load ACP session. Sign this agent in, then retry";

/// What the row of a run shows whose agent could not be started: an error
/// that says nothing of the credential.
const SPAWN_FAILED: &str = "Failed to spawn agent: No such file or directory (os error 2)";

/// A store holding a `running` Claude session whose agent, part-way
/// through its turn, answered the prompt with `auth_required`, and one
/// other Claude session still running, whose last tool call was before
/// that.
struct Scene {
    store: Arc<Store>,
    session_id: String,
    other_id: String,
    /// When the failed turn's connection began.
    began_at: i64,
    /// When it failed: later than every row the scene holds, and no
    /// later than any row a test adds.
    ended_at: i64,
    result: Result<AgentRunOutcome, String>,
}

/// The store's clock, once it has moved on from what it read last: a
/// row stored before this is stamped earlier than the time returned.
fn later() -> i64 {
    let before = crate::store::now_timestamp();
    loop {
        let now = crate::store::now_timestamp();
        if now > before {
            return now;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn tool_call(store: &Store, session_id: &str) {
    store
        .add_session_message(session_id, MessageRole::ToolCall, "Run the tests")
        .expect("tool call");
}

/// A hidden ACP row of `kind`, as the writer stores one.
fn acp_event(store: &Store, session_id: &str, kind: &str, content: serde_json::Value) {
    store
        .add_acp_metadata_message(
            session_id,
            &crate::store::AcpMessageMetadata {
                acp_event_kind: Some(kind.to_string()),
                acp_content: Some(content),
                ..Default::default()
            },
        )
        .expect("acp row");
}

fn running_session(store: &Store, provider: &str) -> Session {
    let session = Session::new_running("work", Path::new("/tmp"))
        .with_provider(provider)
        .with_agent("agent-session-1");
    store.create_session(&session).expect("session");
    session
}

/// What the writer stores when the agent answers a prompt with an error:
/// the error on the session row, and a row for it in the transcript.
fn record_prompt_error(store: &Store, session_id: &str, code: i64) {
    let error = json!({ "code": code, "message": "Authentication required" });
    store
        .merge_session_provider_metadata(session_id, &json!({ "acp": { "promptError": error } }))
        .expect("prompt error");
    acp_event(store, session_id, "prompt_error", error);
}

fn seen_working(by: &str) -> Reading {
    Reading::SeenWorking { by: by.to_string() }
}

/// Every other session was refused, and `probe` is the one to find out.
fn following(probe: &str) -> Reading {
    Reading::Unsettled(cluster::Unsettled::Following {
        session_id: probe.to_string(),
    })
}

/// Every other session was refused, `refused` of them, and this one first:
/// it is the one to find out, and no session's resume has failed.
fn probe(refused: usize) -> Reading {
    Reading::Probe {
        refused,
        after: None,
    }
}

/// This session finds out in place of `after`, whose resume failed with
/// nothing shown of the credential.
fn probe_after(refused: usize, after: &str) -> Reading {
    Reading::Probe {
        refused,
        after: Some(after.to_string()),
    }
}

/// Session `session_id` is being resumed and has shown nothing yet.
fn resuming(session_id: &str) -> Reading {
    Reading::Unsettled(cluster::Unsettled::Resuming {
        session_id: session_id.to_string(),
    })
}

/// End the row of `session_id` as a failed run's is ended, with `error`.
fn fail_run(store: &Store, session_id: &str, error: &str) {
    store
        .update_session_status(session_id, SessionStatus::Error, Some(error), None)
        .expect("the run fails");
}

/// `count` other sessions still working, with nothing recorded since.
fn still_working(count: usize) -> Reading {
    Reading::Unsettled(cluster::Unsettled::Working { count })
}

impl Scene {
    fn new() -> Self {
        let store = Arc::new(Store::in_memory().expect("store"));
        let session_id = running_session(&store, "claude").id;
        let other_id = running_session(&store, "claude").id;
        let began_at = crate::store::now_timestamp();
        tool_call(&store, &session_id);
        tool_call(&store, &other_id);
        record_prompt_error(&store, &session_id, AUTH_REQUIRED_CODE);
        Self {
            store,
            session_id,
            other_id,
            began_at,
            ended_at: later(),
            result: Err(PROMPT_ERROR.to_string()),
        }
    }

    fn turn(&self) -> EndedTurn<'_> {
        EndedTurn {
            result: &self.result,
            prompt_failed: true,
            began_at: self.began_at,
            ended_at: self.ended_at,
            ruled_out: false,
        }
    }

    fn judge(&self, resumes: &AuthResumes) -> Verdict {
        resumes.judge(&self.store, &self.session_id, self.turn(), |_| true)
    }

    /// The resume the scene's turn is judged to have coming, if it is
    /// confirmed.
    fn resume(&self) -> AuthResume {
        match self.judge(&local()) {
            Verdict::Resume(resume) => resume,
            other => panic!("the scene's turn qualifies: {other:?}"),
        }
    }

    /// What one ask after the wait finds, with a run behind every row.
    fn reading(&self) -> Reading {
        ask(&self.store, &self.session_id, &self.resume())
    }

    /// The confirmation of `resume`, with a run behind every row and no
    /// Stop.
    async fn confirm(&self, resumes: &mut AuthResumes, resume: &AuthResume) -> Confirmed {
        self.confirm_for(&self.session_id, resumes, resume).await
    }

    /// [`Self::confirm`], asked by the run of `session_id`.
    async fn confirm_for(
        &self,
        session_id: &str,
        resumes: &mut AuthResumes,
        resume: &AuthResume,
    ) -> Confirmed {
        resumes
            .confirm(
                &self.store,
                session_id,
                resume,
                |_| true,
                &CancellationToken::new(),
            )
            .await
    }

    /// Whether `session_id` still has its resume: a fresh run of it would
    /// be resumed, and its transcript holds no resume prompt.
    fn has_its_resume(&self, session_id: &str) -> bool {
        let unspent = matches!(
            local().judge(&self.store, session_id, self.turn(), |_| true),
            Verdict::Resume(_)
        );
        let prompted = self
            .store
            .session_has_user_message(session_id, AUTH_RESUME_PROMPT)
            .expect("read");
        assert_eq!(unspent, !prompted);
        unspent
    }

    /// Refuse the other session too, after this one, and judge its turn:
    /// the resume it has coming, as its own run sees it.
    fn refuse_the_other(&self) -> AuthResume {
        record_prompt_error(&self.store, &self.other_id, AUTH_REQUIRED_CODE);
        let turn = EndedTurn {
            ended_at: later(),
            ..self.turn()
        };
        match local().judge(&self.store, &self.other_id, turn, |_| true) {
            Verdict::Resume(resume) => resume,
            other => panic!("the other session's turn qualifies: {other:?}"),
        }
    }

    /// What one ask by the other session's run finds.
    fn others_reading(&self, resume: &AuthResume) -> Reading {
        ask(&self.store, &self.other_id, resume)
    }
}

/// One ask by the run of `session_id`: the store read `confirm` hands to
/// the blocking pool and the reading it makes of it, made here on the
/// test's thread. `is_running` is the registry's answer.
fn survey(
    store: &Store,
    session_id: &str,
    resume: &AuthResume,
    is_running: &impl Fn(&str) -> bool,
) -> Result<Reading, Declined> {
    let surveyed = AuthResumes::read_signs(store, session_id, resume)?;
    Ok(AuthResumes::reading(resume, surveyed, is_running))
}

/// [`survey`] with a run behind every `running` row.
fn ask(store: &Store, session_id: &str, resume: &AuthResume) -> Reading {
    survey(store, session_id, resume, &|_| true).expect("the store is read")
}

fn local() -> AuthResumes {
    AuthResumes::for_run(false, None)
}

#[test]
fn a_clustered_mid_turn_auth_required_is_resumed_from_the_stored_agent_session() {
    let scene = Scene::new();

    assert_eq!(
        scene.judge(&local()),
        Verdict::Resume(AuthResume {
            agent_session_id: "agent-session-1".to_string(),
            provider: "claude".to_string(),
            others_working: vec![scene.other_id.clone()],
            failed_at: scene.ended_at,
        })
    );
}

/// The row's prompt error is not enough: the driver must say the agent
/// answered this connection's prompt with an error. A failure during
/// setup, `auth_required` at `session/new` included, never sets the flag.
#[test]
fn an_auth_required_during_setup_is_not_resumed() {
    let scene = Scene::new();
    let turn = EndedTurn {
        prompt_failed: false,
        ..scene.turn()
    };

    assert_eq!(
        local().judge(&scene.store, &scene.session_id, turn, |_| true),
        Verdict::NotAuthRequired
    );
}

#[test]
fn a_prompt_that_failed_on_another_error_is_not_resumed() {
    let scene = Scene::new();
    record_prompt_error(&scene.store, &scene.session_id, -32603);

    assert_eq!(scene.judge(&local()), Verdict::NotAuthRequired);
}

#[test]
fn a_turn_that_completed_or_was_stopped_is_not_resumed() {
    let scene = Scene::new();
    let completed = Ok(AgentRunOutcome::Completed);
    let turn = EndedTurn {
        result: &completed,
        ..scene.turn()
    };
    assert_eq!(
        local().judge(&scene.store, &scene.session_id, turn, |_| true),
        Verdict::NotAuthRequired
    );

    let stopped = EndedTurn {
        ruled_out: true,
        ..scene.turn()
    };
    assert_eq!(
        local().judge(&scene.store, &scene.session_id, stopped, |_| true),
        Verdict::NotAuthRequired
    );
}

/// The clustering condition: with no other session of the agent working,
/// the agent is taken at its word.
#[test]
fn an_auth_required_with_no_other_session_of_the_agent_running_fails() {
    let scene = Scene::new();
    scene
        .store
        .update_session_status(&scene.other_id, SessionStatus::Completed, None, None)
        .expect("the other session ends");

    assert_eq!(
        scene.judge(&local()),
        Verdict::Declined(Declined::NoOtherSessionWorking)
    );
}

#[test]
fn a_running_session_of_another_agent_is_no_cluster() {
    let store = Store::in_memory().expect("store");
    let session_id = running_session(&store, "claude").id;
    running_session(&store, "goose");
    let began_at = crate::store::now_timestamp();
    store
        .add_session_message(&session_id, MessageRole::ToolCall, "Run the tests")
        .expect("tool call");
    record_prompt_error(&store, &session_id, AUTH_REQUIRED_CODE);
    let result = Err(PROMPT_ERROR.to_string());
    let turn = EndedTurn {
        result: &result,
        prompt_failed: true,
        began_at,
        ended_at: began_at,
        ruled_out: false,
    };

    assert_eq!(
        local().judge(&store, &session_id, turn, |_| true),
        Verdict::Declined(Declined::NoOtherSessionWorking)
    );
}

/// A `running` row no run of this process stands behind (one a dead
/// process left, or another instance's) is not a session still working.
#[test]
fn a_running_row_with_no_run_behind_it_is_no_cluster() {
    let scene = Scene::new();

    let verdict = local().judge(&scene.store, &scene.session_id, scene.turn(), |_| false);

    assert_eq!(verdict, Verdict::Declined(Declined::NoOtherSessionWorking));
}

/// The registry is asked about the other sessions, never this one.
#[test]
fn the_session_itself_does_not_count_towards_its_cluster() {
    let scene = Scene::new();
    scene
        .store
        .update_session_status(&scene.other_id, SessionStatus::Completed, None, None)
        .expect("the other session ends");
    let asked = std::cell::RefCell::new(Vec::new());

    let verdict = local().judge(&scene.store, &scene.session_id, scene.turn(), |id| {
        asked.borrow_mut().push(id.to_string());
        true
    });

    assert_eq!(verdict, Verdict::Declined(Declined::NoOtherSessionWorking));
    assert!(asked.borrow().is_empty(), "{:?}", asked.borrow());
}

/// A workstation's agent has its own credential: its session says
/// nothing about this machine's.
#[test]
fn a_running_session_on_a_remote_workspace_is_no_cluster() {
    let scene = Scene::new();
    scene
        .store
        .update_session_status(&scene.other_id, SessionStatus::Completed, None, None)
        .expect("the local other session ends");
    let project = Project::new("acme/widgets");
    scene.store.create_project(&project).expect("project");
    let remote = Branch::new_remote(&project.id, "feature", "main", "ws-1");
    scene.store.create_branch(&remote).expect("remote branch");
    let local_branch = Branch::new(&project.id, "local", "main");
    scene.store.create_branch(&local_branch).expect("branch");
    let on_workstation = Session::new_running("work", Path::new("/tmp"))
        .with_provider("claude")
        .with_branch(&remote.id);
    scene.store.create_session(&on_workstation).expect("remote");

    assert_eq!(
        scene.judge(&local()),
        Verdict::Declined(Declined::NoOtherSessionWorking)
    );

    // A session on a local branch of the same project is one.
    let on_this_machine = Session::new_running("work", Path::new("/tmp"))
        .with_provider("claude")
        .with_branch(&local_branch.id);
    scene.store.create_session(&on_this_machine).expect("local");
    assert!(matches!(scene.judge(&local()), Verdict::Resume(_)));
}

/// An agent refused on its turn's first request has shown nothing about
/// its credential in this turn: signed out is the likely reading, and
/// the user hears it at once.
#[test]
fn an_auth_required_before_the_agent_reached_its_provider_in_the_turn_fails() {
    let scene = Scene::new();
    // The turn began after everything the agent recorded.
    let turn = EndedTurn {
        began_at: crate::store::now_timestamp() + 60_000,
        ..scene.turn()
    };

    assert_eq!(
        local().judge(&scene.store, &scene.session_id, turn, |_| true),
        Verdict::Declined(Declined::TurnNotUnderWay)
    );
}

/// Text alone does not show a request got through: the agent prints its
/// own failure as a message.
#[test]
fn agent_text_alone_does_not_put_the_turn_under_way() {
    let store = Store::in_memory().expect("store");
    let session_id = running_session(&store, "claude").id;
    running_session(&store, "claude");
    let began_at = crate::store::now_timestamp();
    store
        .add_session_message(&session_id, MessageRole::Assistant, "Please run /login")
        .expect("text");
    record_prompt_error(&store, &session_id, AUTH_REQUIRED_CODE);
    let result = Err(PROMPT_ERROR.to_string());
    let turn = EndedTurn {
        result: &result,
        prompt_failed: true,
        began_at,
        ended_at: began_at,
        ruled_out: false,
    };

    assert_eq!(
        local().judge(&store, &session_id, turn, |_| true),
        Verdict::Declined(Declined::TurnNotUnderWay)
    );
}

#[test]
fn a_remote_session_is_not_resumed() {
    let scene = Scene::new();

    assert_eq!(
        scene.judge(&AuthResumes::for_run(true, None)),
        Verdict::Declined(Declined::RemoteSession)
    );
}

#[test]
fn a_session_with_no_agent_session_to_load_is_not_resumed() {
    let store = Store::in_memory().expect("store");
    let session = Session::new_running("work", Path::new("/tmp")).with_provider("claude");
    store.create_session(&session).expect("session");
    running_session(&store, "claude");
    let began_at = crate::store::now_timestamp();
    store
        .add_session_message(&session.id, MessageRole::ToolCall, "Run the tests")
        .expect("tool call");
    record_prompt_error(&store, &session.id, AUTH_REQUIRED_CODE);
    let result = Err(PROMPT_ERROR.to_string());
    let turn = EndedTurn {
        result: &result,
        prompt_failed: true,
        began_at,
        ended_at: began_at,
        ruled_out: false,
    };

    assert_eq!(
        local().judge(&store, &session.id, turn, |_| true),
        Verdict::Declined(Declined::NoAgentSession)
    );
}

/// The row records no provider for a session started without one until
/// the runner resolves it; the run's configured provider stands in.
#[test]
fn the_runs_provider_stands_in_for_a_row_that_records_none() {
    let store = Store::in_memory().expect("store");
    let session = Session::new_running("work", Path::new("/tmp")).with_agent("agent-1");
    store.create_session(&session).expect("session");
    running_session(&store, "claude");
    let began_at = crate::store::now_timestamp();
    store
        .add_session_message(&session.id, MessageRole::ToolCall, "Run the tests")
        .expect("tool call");
    record_prompt_error(&store, &session.id, AUTH_REQUIRED_CODE);
    let result = Err(PROMPT_ERROR.to_string());
    let turn = EndedTurn {
        result: &result,
        prompt_failed: true,
        began_at,
        ended_at: began_at,
        ruled_out: false,
    };

    assert_eq!(
        AuthResumes::for_run(false, None).judge(&store, &session.id, turn, |_| true),
        Verdict::Declined(Declined::NoOtherSessionWorking)
    );
    assert!(matches!(
        AuthResumes::for_run(false, Some("claude")).judge(&store, &session.id, turn, |_| true),
        Verdict::Resume(_)
    ));
}

/// Once per session: the run that resumed does not resume again, and
/// neither does a later run of the session, which starts with no memory
/// of its own and reads the transcript.
#[tokio::test(start_paused = true)]
async fn a_second_auth_required_is_the_sessions_error() {
    let scene = Scene::new();
    let mut resumes = local();

    let first = resumes
        .after_turn(&scene.store, &scene.session_id, scene.turn(), |_| true)
        .expect("the first auth_required qualifies");
    tool_call(&scene.store, &scene.other_id);
    assert_eq!(
        scene.confirm(&mut resumes, &first).await,
        Confirmed::Resume { probe: false }
    );
    // Confirmed, and before the prompt row is stored, the run remembers.
    assert_eq!(
        scene.judge(&resumes),
        Verdict::Declined(Declined::AlreadyResumed)
    );
    assert_eq!(
        resumes.after_turn(&scene.store, &scene.session_id, scene.turn(), |_| true),
        None
    );

    // A later run of the session: nothing in memory, the row in the
    // transcript.
    assert!(matches!(scene.judge(&local()), Verdict::Resume(_)));
    let prompt = resumes
        .store_prompt(&scene.store, &scene.session_id)
        .expect("prompt row");
    assert_eq!(prompt, AUTH_RESUME_PROMPT);
    assert_eq!(
        scene.judge(&local()),
        Verdict::Declined(Declined::AlreadyResumed)
    );
}

/// The resume is made on evidence: another session of the agent made a
/// tool call after this turn failed, which its provider has to have
/// answered for. Asked once, with nothing to wait for.
#[tokio::test(start_paused = true)]
async fn a_resume_is_confirmed_by_another_session_answered_after_the_failure() {
    let scene = Scene::new();
    let resume = scene.resume();
    let mut resumes = local();
    tool_call(&scene.store, &scene.other_id);
    let asked_at = tokio::time::Instant::now();

    assert_eq!(scene.reading(), seen_working(&scene.other_id));
    assert_eq!(
        scene.confirm(&mut resumes, &resume).await,
        Confirmed::Resume { probe: false }
    );
    assert_eq!(asked_at.elapsed(), Duration::ZERO);
}

/// The other session here has not failed, and its last tool call was
/// before this turn failed: it shows nothing yet. The session asks again
/// for as long as it may, and is then failed with nothing spent. Once the
/// user has signed in, a later run of the session can still be resumed.
#[tokio::test(start_paused = true)]
async fn a_failure_no_other_session_was_answered_after_is_not_resumed() {
    let scene = Scene::new();
    let resume = scene.resume();
    let mut resumes = local();
    let asked_at = tokio::time::Instant::now();

    assert_eq!(scene.reading(), still_working(1));
    assert_eq!(
        scene.confirm(&mut resumes, &resume).await,
        Confirmed::Declined
    );
    assert_eq!(asked_at.elapsed(), Asking::DEFAULT.within);

    assert!(matches!(scene.judge(&resumes), Verdict::Resume(_)));
    assert!(!scene
        .store
        .session_has_user_message(&scene.session_id, AUTH_RESUME_PROMPT)
        .expect("read"));
    tool_call(&scene.store, &scene.other_id);
    assert_eq!(
        scene.confirm(&mut resumes, &resume).await,
        Confirmed::Resume { probe: false }
    );
}

/// A tool's result is the tool finishing on this machine. A session that
/// was in the middle of a long command when the credential went records
/// one before its own request is refused, and its agent then prints the
/// refusal as text. Neither shows a request got through.
#[test]
fn a_tool_result_or_agent_text_after_the_failure_shows_nothing() {
    let scene = Scene::new();
    scene
        .store
        .add_session_message(&scene.other_id, MessageRole::ToolResult, "ok")
        .expect("tool result");
    scene
        .store
        .add_session_message(&scene.other_id, MessageRole::Assistant, "Please run /login")
        .expect("text");
    acp_event(
        &scene.store,
        &scene.other_id,
        "response_result",
        json!({ "type": "result", "subtype": "success", "is_error": true }),
    );

    assert_eq!(scene.reading(), still_working(1));
    // The wider read, which asks whether a turn was under way, does
    // count the tool result.
    assert!(scene
        .store
        .session_reached_provider_since(&scene.other_id, scene.ended_at)
        .expect("read"));
}

/// A turn that ended well after the failure was answered to its end.
#[test]
fn a_turn_another_session_finished_after_the_failure_confirms() {
    for (kind, content) in [
        ("prompt_response", json!({ "stopReason": "end_turn" })),
        ("prompt_response", json!({ "stopReason": "max_tokens" })),
        (
            "response_result",
            json!({ "type": "result", "subtype": "success", "is_error": false }),
        ),
    ] {
        let scene = Scene::new();
        acp_event(&scene.store, &scene.other_id, kind, content.clone());

        assert_eq!(
            scene.reading(),
            seen_working(&scene.other_id),
            "{kind} {content}"
        );
    }
}

/// The driver records a prompt response for any stop reason. The one a
/// session gives when it is stopped, or when its turn is cancelled to make
/// way for a message steered into it, is the agent's own answer to the
/// cancel: no provider took the credential for it. Stopping or messaging
/// another session during the wait must not confirm the resume.
#[tokio::test(start_paused = true)]
async fn a_cancelled_turns_prompt_response_does_not_confirm_the_resume() {
    let scene = Scene::new();
    let resume = scene.resume();
    let mut resumes = local();
    acp_event(
        &scene.store,
        &scene.other_id,
        "prompt_response",
        json!({ "stopReason": "cancelled", "usage": { "totalTokens": 12 } }),
    );

    // Steered into: the other session works on, with nothing shown.
    assert_eq!(scene.reading(), still_working(1));
    assert_eq!(
        scene.confirm(&mut resumes, &resume).await,
        Confirmed::Declined
    );
    assert!(matches!(scene.judge(&resumes), Verdict::Resume(_)));

    // Stopped: it is gone, and there is nothing to wait for.
    scene
        .store
        .update_session_status(&scene.other_id, SessionStatus::Cancelled, None, None)
        .expect("the other session is stopped");
    let asked_at = tokio::time::Instant::now();
    assert_eq!(
        survey(&scene.store, &scene.session_id, &resume, &|_| true),
        Ok(Reading::NothingToWaitFor)
    );
    assert_eq!(
        scene.confirm(&mut resumes, &resume).await,
        Confirmed::Declined
    );
    assert_eq!(asked_at.elapsed(), Duration::ZERO);

    // The read that asks whether a turn was under way is not narrowed.
    assert!(scene
        .store
        .session_reached_provider_since(&scene.other_id, scene.ended_at)
        .expect("read"));
}

/// The reviewer's interleaving. This session is refused; another's
/// response, asked for while the credential still worked, streams a tool
/// call after that; its next request is then refused too. The tool call is
/// newer than this session's failure and shows nothing: the session that
/// made it was refused after it. A third session, still working with
/// nothing recorded, keeps the two from being a cluster that was refused
/// whole, so the only thing that could resume this one is that tool call.
#[tokio::test(start_paused = true)]
async fn an_answer_its_session_was_refused_after_does_not_confirm_the_resume() {
    let scene = Scene::new();
    running_session(&scene.store, "claude");
    let resume = scene.resume();
    let mut resumes = local();

    tool_call(&scene.store, &scene.other_id);
    assert_eq!(scene.reading(), seen_working(&scene.other_id));
    record_prompt_error(&scene.store, &scene.other_id, AUTH_REQUIRED_CODE);

    assert_eq!(scene.reading(), still_working(1));
    assert_eq!(
        scene.confirm(&mut resumes, &resume).await,
        Confirmed::Declined
    );
    // Nothing spent, and no prompt row.
    assert!(matches!(scene.judge(&resumes), Verdict::Resume(_)));
    assert!(!scene
        .store
        .session_has_user_message(&scene.session_id, AUTH_RESUME_PROMPT)
        .expect("read"));

    // A refusal with another code is some other failure of that turn, and
    // leaves the answer before it standing.
    let scene = Scene::new();
    tool_call(&scene.store, &scene.other_id);
    record_prompt_error(&scene.store, &scene.other_id, -32603);
    assert_eq!(scene.reading(), seen_working(&scene.other_id));

    // The session that was refused after its answer and has since been
    // answered again, on a later turn, shows the credential working.
    let scene = Scene::new();
    tool_call(&scene.store, &scene.other_id);
    record_prompt_error(&scene.store, &scene.other_id, AUTH_REQUIRED_CODE);
    scene
        .store
        .add_session_message(&scene.other_id, MessageRole::User, "try again")
        .expect("message");
    tool_call(&scene.store, &scene.other_id);
    assert_eq!(scene.reading(), seen_working(&scene.other_id));
}

/// The session's own rows say nothing about whether it would be
/// answered now.
#[test]
fn the_sessions_own_tool_call_does_not_confirm_its_resume() {
    let scene = Scene::new();
    tool_call(&scene.store, &scene.session_id);

    assert_eq!(scene.reading(), still_working(1));
}

/// A session that was working when the turn failed and finished during
/// the wait is no longer `running`, and what it recorded still counts.
#[test]
fn a_session_that_ended_during_the_wait_still_confirms() {
    let scene = Scene::new();
    let resume = scene.resume();
    tool_call(&scene.store, &scene.other_id);
    scene
        .store
        .update_session_status(&scene.other_id, SessionStatus::Completed, None, None)
        .expect("the other session ends");

    assert_eq!(
        survey(&scene.store, &scene.session_id, &resume, &|_| true),
        Ok(seen_working(&scene.other_id))
    );
}

/// A session of the agent started on this machine during the wait was
/// not among those working when the turn failed. Its first tool call
/// shows the credential works all the same; one of another agent, or
/// one on a workstation, shows nothing about it.
#[test]
fn a_session_started_during_the_wait_confirms_if_it_shares_the_credential() {
    let scene = Scene::new();
    let resume = scene.resume();
    let seen = || survey(&scene.store, &scene.session_id, &resume, &|_| true);

    let other_agent = running_session(&scene.store, "goose");
    tool_call(&scene.store, &other_agent.id);
    let project = Project::new("acme/widgets");
    scene.store.create_project(&project).expect("project");
    let remote = Branch::new_remote(&project.id, "feature", "main", "ws-1");
    scene.store.create_branch(&remote).expect("remote branch");
    let on_workstation = Session::new_running("work", Path::new("/tmp"))
        .with_provider("claude")
        .with_branch(&remote.id);
    scene.store.create_session(&on_workstation).expect("remote");
    tool_call(&scene.store, &on_workstation.id);
    assert_eq!(seen(), Ok(still_working(1)));

    let started = running_session(&scene.store, "claude");
    assert_eq!(seen(), Ok(still_working(2)));
    tool_call(&scene.store, &started.id);
    assert_eq!(seen(), Ok(seen_working(&started.id)));
}

/// A `running` row no run of this process stands behind is evidence if its
/// provider answered it after the failure, whoever wrote that, and nothing
/// else: it is not a session still working, and a refusal on it, from
/// whenever its process died, does not make a cluster that was refused
/// whole.
#[test]
fn a_running_row_with_no_run_behind_it_counts_only_for_an_answer() {
    let scene = Scene::new();
    let resume = scene.resume();
    let left_behind = running_session(&scene.store, "claude");
    record_prompt_error(&scene.store, &left_behind.id, AUTH_REQUIRED_CODE);
    let other_id = scene.other_id.clone();
    let reading = || {
        survey(&scene.store, &scene.session_id, &resume, &|id| {
            id == other_id
        })
    };

    assert_eq!(reading(), Ok(still_working(1)));
    // With the other session refused, the two that have runs are the
    // cluster; the row left behind is not waited for or followed.
    record_prompt_error(&scene.store, &scene.other_id, AUTH_REQUIRED_CODE);
    assert_eq!(reading(), Ok(probe(1)));

    scene
        .store
        .add_session_message(&left_behind.id, MessageRole::User, "try again")
        .expect("message");
    tool_call(&scene.store, &left_behind.id);
    assert_eq!(reading(), Ok(seen_working(&left_behind.id)));
}

/// The resume prompt of another session's transcript is not this one's.
#[test]
fn another_sessions_resume_does_not_spend_this_sessions() {
    let scene = Scene::new();
    local()
        .store_prompt(&scene.store, &scene.other_id)
        .expect("prompt row");

    assert!(matches!(scene.judge(&local()), Verdict::Resume(_)));
}

/// A declined turn spends nothing: the session may still be resumed when
/// a later turn qualifies.
#[test]
fn a_declined_auth_required_does_not_spend_the_resume() {
    let scene = Scene::new();
    let mut resumes = local();

    assert_eq!(
        resumes.after_turn(&scene.store, &scene.session_id, scene.turn(), |_| false),
        None
    );
    assert!(resumes
        .after_turn(&scene.store, &scene.session_id, scene.turn(), |_| true)
        .is_some());
    // Nor does a turn that qualified until its resume is confirmed.
    assert!(resumes
        .after_turn(&scene.store, &scene.session_id, scene.turn(), |_| true)
        .is_some());
}

#[tokio::test(start_paused = true)]
async fn the_resume_waits_half_a_minute_to_a_minute() {
    let started = tokio::time::Instant::now();

    let end = local()
        .wait_before("session", &CancellationToken::new())
        .await;

    assert_eq!(end, BackoffEnd::Elapsed);
    let waited = started.elapsed();
    assert!(
        (Duration::from_secs(30)..=Duration::from_secs(60)).contains(&waited),
        "waited {waited:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_ends_the_wait_before_the_resume_at_once() {
    let cancel = CancellationToken::new();
    let started = tokio::time::Instant::now();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(7)).await;
        stop.cancel();
    });

    let end = local().wait_before("session", &cancel).await;

    assert_eq!(end, BackoffEnd::Stopped);
    assert_eq!(started.elapsed(), Duration::from_secs(7));
}

/// Sessions refused together make no request while they wait, so none can
/// show the others the credential works. The one refused first is resumed
/// to find out, at once when its wait is over; the other waits for what the
/// first one's fresh agent gets, and is resumed on its first answer. A
/// refresh that failed for both at once therefore ends with both resumed.
#[tokio::test(start_paused = true)]
async fn of_sessions_refused_together_the_first_is_the_probe_and_its_answer_resumes_the_rest() {
    let scene = Scene::new();
    let resume = scene.resume();
    let others = scene.refuse_the_other();
    let mut resumes = local();
    let mut others_resumes = local();

    assert_eq!(scene.reading(), probe(1));
    assert_eq!(scene.others_reading(&others), following(&scene.session_id));
    let asked_at = tokio::time::Instant::now();
    assert_eq!(
        scene.confirm(&mut resumes, &resume).await,
        Confirmed::Resume { probe: true }
    );
    assert_eq!(asked_at.elapsed(), Duration::ZERO);
    // The probe is the session's one resume.
    assert_eq!(
        scene.judge(&resumes),
        Verdict::Declined(Declined::AlreadyResumed)
    );

    // The other asks from its own wait's end, 10 s before the probe's
    // prompt row is stored and 22 s before the probe's agent makes a tool
    // call. It is resumed by its first ask after that.
    let probe = async {
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(scene.others_reading(&others), following(&scene.session_id));
        resumes
            .store_prompt(&scene.store, &scene.session_id)
            .expect("prompt row");
        assert_eq!(
            scene.others_reading(&others),
            Reading::Unsettled(cluster::Unsettled::Resuming {
                session_id: scene.session_id.clone()
            })
        );
        tokio::time::sleep(Duration::from_secs(12)).await;
        tool_call(&scene.store, &scene.session_id);
    };
    let (confirmed, ()) = tokio::join!(
        scene.confirm_for(&scene.other_id, &mut others_resumes, &others),
        probe
    );

    assert_eq!(confirmed, Confirmed::Resume { probe: false });
    assert_eq!(asked_at.elapsed(), Duration::from_secs(25));
    assert_eq!(
        scene.others_reading(&others),
        seen_working(&scene.session_id)
    );
}

/// A sign-out refuses the probe's fresh agent as it refused the rest. The
/// session that waited for the probe then fails at its next ask, with no
/// agent started and its resume unspent: the sessions refused together
/// cost one agent launch between them.
#[tokio::test(start_paused = true)]
async fn a_probe_refused_again_fails_the_session_that_waited_for_it_with_nothing_spent() {
    let scene = Scene::new();
    let resume = scene.resume();
    let others = scene.refuse_the_other();
    let mut resumes = local();
    let mut others_resumes = local();
    assert_eq!(
        scene.confirm(&mut resumes, &resume).await,
        Confirmed::Resume { probe: true }
    );
    let asked_at = tokio::time::Instant::now();

    let probe = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        resumes
            .store_prompt(&scene.store, &scene.session_id)
            .expect("prompt row");
        tokio::time::sleep(Duration::from_secs(4)).await;
        record_prompt_error(&scene.store, &scene.session_id, AUTH_REQUIRED_CODE);
    };
    let (confirmed, ()) = tokio::join!(
        scene.confirm_for(&scene.other_id, &mut others_resumes, &others),
        probe
    );

    assert_eq!(confirmed, Confirmed::Declined);
    assert_eq!(asked_at.elapsed(), Duration::from_secs(10));
    assert_eq!(
        scene.others_reading(&others),
        Reading::RefusedAgain {
            by: scene.session_id.clone()
        }
    );
    assert!(scene.has_its_resume(&scene.other_id));
    // The probe itself: its second refusal is the session's error.
    assert_eq!(
        scene.judge(&resumes),
        Verdict::Declined(Declined::AlreadyResumed)
    );
}

/// The probe's fresh agent does not get as far as the prompt: it is
/// refused during setup (`session/load`, as an agent that checks the
/// credential there refuses a signed-out user). The driver stores a prompt
/// error only for a refused prompt, so the probe's transcript ends at its
/// resume prompt, and its run fails with the driver's `auth_required`
/// sentence on its row. That is the credential refused again: the sessions
/// that waited for the probe fail at their next ask and none of them takes
/// its place. The cluster's one launch has been made.
#[tokio::test(start_paused = true)]
async fn a_probe_refused_during_setup_fails_the_sessions_that_waited_for_it() {
    let scene = Scene::new();
    let resume = scene.resume();
    let others = scene.refuse_the_other();
    let third = running_session(&scene.store, "claude");
    tool_call(&scene.store, &third.id);
    record_prompt_error(&scene.store, &third.id, AUTH_REQUIRED_CODE);
    let thirds = AuthResume {
        others_working: vec![scene.session_id.clone(), scene.other_id.clone()],
        failed_at: later(),
        ..others.clone()
    };
    let mut resumes = local();
    let mut others_resumes = local();
    assert_eq!(
        scene.confirm(&mut resumes, &resume).await,
        Confirmed::Resume { probe: true }
    );
    let asked_at = tokio::time::Instant::now();

    let probe = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        resumes
            .store_prompt(&scene.store, &scene.session_id)
            .expect("prompt row");
        tokio::time::sleep(Duration::from_secs(4)).await;
        // While it runs it is waited for, by both.
        assert_eq!(scene.others_reading(&others), resuming(&scene.session_id));
        assert_eq!(
            ask(&scene.store, &third.id, &thirds),
            resuming(&scene.session_id)
        );
        // The setup failed: the run's error, and no row in the transcript.
        fail_run(&scene.store, &scene.session_id, LOAD_REFUSED);
    };
    let (confirmed, ()) = tokio::join!(
        scene.confirm_for(&scene.other_id, &mut others_resumes, &others),
        probe
    );

    // Its first ask after the probe's run failed, with nothing started.
    assert_eq!(confirmed, Confirmed::Declined);
    assert_eq!(asked_at.elapsed(), Duration::from_secs(10));
    let refused_again = Reading::RefusedAgain {
        by: scene.session_id.clone(),
    };
    assert_eq!(scene.others_reading(&others), refused_again);
    assert!(!scene
        .store
        .session_has_user_message(&scene.other_id, AUTH_RESUME_PROMPT)
        .expect("read"));
    assert!(matches!(
        others_resumes.judge(&scene.store, &scene.other_id, scene.turn(), |_| true),
        Verdict::Resume(_)
    ));

    // Nor is the third the probe, before the second has failed or after:
    // refused last, it would have been next in line once the second went.
    assert_eq!(ask(&scene.store, &third.id, &thirds), refused_again);
    fail_run(&scene.store, &scene.other_id, "refused");
    assert_eq!(ask(&scene.store, &third.id, &thirds), refused_again);
    assert_eq!(
        scene.confirm_for(&third.id, &mut local(), &thirds).await,
        Confirmed::Declined
    );
}

/// Three sessions refused one after another, and the resume each has
/// coming as its own run judges it: the scene's session first, then the
/// scene's other session, then a third.
struct Three {
    scene: Scene,
    first: AuthResume,
    second: AuthResume,
    third_id: String,
    third: AuthResume,
}

impl Three {
    fn refused_in_turn() -> Self {
        let scene = Scene::new();
        let first = scene.resume();
        let second = scene.refuse_the_other();
        let third_id = running_session(&scene.store, "claude").id;
        tool_call(&scene.store, &third_id);
        record_prompt_error(&scene.store, &third_id, AUTH_REQUIRED_CODE);
        let third = AuthResume {
            others_working: vec![scene.session_id.clone(), scene.other_id.clone()],
            failed_at: later(),
            ..second.clone()
        };
        Self {
            scene,
            first,
            second,
            third_id,
            third,
        }
    }

    fn store(&self) -> &Store {
        &self.scene.store
    }

    /// What one ask by the second session's run finds, and by the third's.
    fn readings(&self) -> (Reading, Reading) {
        (
            ask(self.store(), &self.scene.other_id, &self.second),
            ask(self.store(), &self.third_id, &self.third),
        )
    }

    /// Resume `session_id` as the probe: its prompt row is stored, and its
    /// fresh agent is about to be started.
    fn resume_as_probe(&self, session_id: &str) {
        local()
            .store_prompt(self.store(), session_id)
            .expect("prompt row");
    }
}

/// The probe's fresh agent took the resume prompt and the prompt then
/// failed on an error that was not `auth_required`: the provider was
/// overloaded, say. The probe's run fails, and that says nothing of the
/// credential, so the sessions that waited for it are not failed on it.
/// The one refused next finds out in the probe's place, and the third
/// follows that one.
#[tokio::test(start_paused = true)]
async fn a_probe_whose_prompt_failed_on_another_error_does_not_fail_the_sessions_that_waited() {
    let three = Three::refused_in_turn();
    let scene = &three.scene;
    let mut firsts = local();
    assert_eq!(
        scene.confirm(&mut firsts, &three.first).await,
        Confirmed::Resume { probe: true }
    );
    three.resume_as_probe(&scene.session_id);
    assert_eq!(
        three.readings(),
        (resuming(&scene.session_id), resuming(&scene.session_id))
    );

    // What the writer and the runner leave of a prompt the agent answered
    // with an internal error: the row for it, and the run's end.
    record_prompt_error(&scene.store, &scene.session_id, -32603);
    fail_run(&scene.store, &scene.session_id, "provider overloaded");

    assert_eq!(
        three.readings(),
        (
            probe_after(2, &scene.session_id),
            following(&scene.other_id)
        )
    );
    let mut seconds = local();
    let asked_at = tokio::time::Instant::now();
    assert_eq!(
        scene
            .confirm_for(&scene.other_id, &mut seconds, &three.second)
            .await,
        Confirmed::Resume { probe: true }
    );
    assert_eq!(asked_at.elapsed(), Duration::ZERO);

    // The second's fresh agent is answered: the third is resumed on that.
    three.resume_as_probe(&scene.other_id);
    assert_eq!(three.readings().1, resuming(&scene.other_id));
    tool_call(&scene.store, &scene.other_id);
    assert_eq!(three.readings().1, seen_working(&scene.other_id));
    assert_eq!(
        scene
            .confirm_for(&three.third_id, &mut local(), &three.third)
            .await,
        Confirmed::Resume { probe: false }
    );
}

/// The probe is handed on once. The probe's agent cannot be started, the
/// session refused next is resumed in its place, and its agent cannot be
/// started either. The sessions still waiting fail with their own errors
/// and their resumes unspent, and none of them is the next probe: a run of
/// failing probes costs two launches, however many sessions wait.
#[tokio::test(start_paused = true)]
async fn a_second_probe_that_fails_ends_the_handing_on() {
    let three = Three::refused_in_turn();
    let scene = &three.scene;
    let fourth_id = running_session(&scene.store, "claude").id;
    tool_call(&scene.store, &fourth_id);
    record_prompt_error(&scene.store, &fourth_id, AUTH_REQUIRED_CODE);
    let fourth = AuthResume {
        others_working: vec![
            scene.session_id.clone(),
            scene.other_id.clone(),
            three.third_id.clone(),
        ],
        failed_at: later(),
        ..three.third.clone()
    };
    let fourths = || ask(&scene.store, &fourth_id, &fourth);

    three.resume_as_probe(&scene.session_id);
    fail_run(&scene.store, &scene.session_id, SPAWN_FAILED);
    // One failed: the second is next, and the others follow it.
    assert_eq!(
        three.readings(),
        (
            probe_after(3, &scene.session_id),
            following(&scene.other_id)
        )
    );
    assert_eq!(fourths(), following(&scene.other_id));

    three.resume_as_probe(&scene.other_id);
    assert_eq!(three.readings().1, resuming(&scene.other_id));
    fail_run(&scene.store, &scene.other_id, SPAWN_FAILED);

    // Two failed: nobody is next, whichever of the two left was refused
    // first.
    let failed = Reading::ResumesFailed {
        by: vec![scene.session_id.clone(), scene.other_id.clone()],
    };
    assert_eq!(three.readings().1, failed);
    assert_eq!(fourths(), failed);
    let mut thirds = local();
    let asked_at = tokio::time::Instant::now();
    assert_eq!(
        scene
            .confirm_for(&three.third_id, &mut thirds, &three.third)
            .await,
        Confirmed::Declined
    );
    assert_eq!(
        scene.confirm_for(&fourth_id, &mut local(), &fourth).await,
        Confirmed::Declined
    );
    assert_eq!(asked_at.elapsed(), Duration::ZERO);
    for session_id in [&three.third_id, &fourth_id] {
        assert!(!scene
            .store
            .session_has_user_message(session_id, AUTH_RESUME_PROMPT)
            .expect("read"));
    }
    assert!(matches!(
        thirds.judge(&scene.store, &three.third_id, scene.turn(), |_| true),
        Verdict::Resume(_)
    ));
    // The third failing changes nothing for the fourth.
    fail_run(&scene.store, &three.third_id, "refused");
    assert_eq!(fourths(), failed);
}

/// A failed run that is to be resumed automatically ends `paused`, not in
/// `error`: the probe's fresh agent met a rate limit, say. That is a run
/// that ended by itself without showing anything of the credential, the
/// same as one that failed, so it hands the probe on once and counts
/// toward the bound. Read as a run that merely ended, it would hand the
/// probe on with no bound at all.
#[tokio::test(start_paused = true)]
async fn a_probe_whose_run_was_paused_counts_as_a_failed_probe() {
    let three = Three::refused_in_turn();
    let scene = &three.scene;
    let pause = |session_id: &str| {
        scene
            .store
            .update_session_status(session_id, SessionStatus::Paused, None, None)
            .expect("the run is paused");
    };

    three.resume_as_probe(&scene.session_id);
    pause(&scene.session_id);
    assert_eq!(
        three.readings(),
        (
            probe_after(2, &scene.session_id),
            following(&scene.other_id)
        )
    );

    three.resume_as_probe(&scene.other_id);
    pause(&scene.other_id);
    assert_eq!(
        three.readings().1,
        Reading::ResumesFailed {
            by: vec![scene.session_id.clone(), scene.other_id.clone()],
        }
    );
    assert_eq!(
        scene
            .confirm_for(&three.third_id, &mut local(), &three.third)
            .await,
        Confirmed::Declined
    );
}

/// A session resumed in an earlier run, whose resume failed then, and
/// which its user has since messaged: it is working on that message when
/// this session's turn is refused, and its run then fails before its agent
/// is answered. The store reports its resume prompt whatever was sent
/// after it, and the prompt is from before this failure: the run that
/// failed was not a resume made to find out about it. The session is one
/// more that was refused. It is not a probe that failed, which would count
/// towards the limit on handing the probe on, and not a fresh agent
/// refused again, which would fail this session with nothing started.
#[test]
fn a_resume_that_failed_in_an_earlier_run_is_not_a_probe_of_this_failure() {
    let store = Arc::new(Store::in_memory().expect("store"));
    let session_id = running_session(&store, "claude").id;
    let earlier_id = running_session(&store, "claude").id;
    // The earlier run: refused, resumed, and the resume failed.
    tool_call(&store, &earlier_id);
    record_prompt_error(&store, &earlier_id, AUTH_REQUIRED_CODE);
    local()
        .store_prompt(&store, &earlier_id)
        .expect("prompt row");
    fail_run(&store, &earlier_id, SPAWN_FAILED);
    // Its user's message since, and the run that works on it.
    store
        .add_session_message(&earlier_id, MessageRole::User, "try again")
        .expect("message");
    store
        .update_session_status(&earlier_id, SessionStatus::Running, None, None)
        .expect("the session runs again");
    // This session's turn, refused part-way through.
    let began_at = later();
    tool_call(&store, &session_id);
    record_prompt_error(&store, &session_id, AUTH_REQUIRED_CODE);
    let result = Err(PROMPT_ERROR.to_string());
    let turn = EndedTurn {
        result: &result,
        prompt_failed: true,
        began_at,
        ended_at: later(),
        ruled_out: false,
    };
    let Verdict::Resume(resume) = local().judge(&store, &session_id, turn, |_| true) else {
        panic!("the turn qualifies");
    };
    assert_eq!(resume.others_working, vec![earlier_id.clone()]);
    let reading = || ask(&store, &session_id, &resume);

    // While it runs it may yet be answered.
    assert_eq!(reading(), resuming(&earlier_id));
    // Its run fails, on whatever error: one more session that was
    // refused, and this one is the first to find out.
    fail_run(&store, &earlier_id, SPAWN_FAILED);
    assert_eq!(reading(), probe(1));
    fail_run(&store, &earlier_id, LOAD_REFUSED);
    assert_eq!(reading(), probe(1));

    // Beside a probe of this failure that did fail, it is not a second:
    // the probe is still handed on.
    let failed_probe = running_session(&store, "claude").id;
    tool_call(&store, &failed_probe);
    record_prompt_error(&store, &failed_probe, AUTH_REQUIRED_CODE);
    let resume = AuthResume {
        others_working: vec![earlier_id.clone(), failed_probe.clone()],
        ..resume
    };
    local()
        .store_prompt(&store, &failed_probe)
        .expect("prompt row");
    fail_run(&store, &failed_probe, SPAWN_FAILED);
    assert_eq!(
        ask(&store, &session_id, &resume),
        probe_after(2, &failed_probe)
    );
}

/// An ask reads the rows on the blocking pool and asks the registry
/// afterwards, on the session's thread. A probe whose run ends in between
/// has a row that read `running`, so how it ended was not read, and no
/// run. It counts as still resuming for that ask. Read as ended, it would
/// look like a probe its user stopped, and the session refused next would
/// be resumed in its place whatever the probe's run failed on: here, a
/// refusal during setup, which fails that session at its next ask with
/// nothing started.
#[test]
fn a_probe_whose_run_ends_between_an_asks_read_and_its_reading_is_still_resuming() {
    let scene = Scene::new();
    let others = scene.refuse_the_other();
    local()
        .store_prompt(&scene.store, &scene.session_id)
        .expect("prompt row");

    // The read: the probe's row is `running`.
    let surveyed =
        AuthResumes::read_signs(&scene.store, &scene.other_id, &others).expect("the store is read");
    // The probe's run ends: its row, and then its place in the registry.
    fail_run(&scene.store, &scene.session_id, LOAD_REFUSED);
    let no_run_for_the_probe = |id: &str| id != scene.session_id;

    assert_eq!(
        AuthResumes::reading(&others, surveyed, &no_run_for_the_probe),
        resuming(&scene.session_id)
    );
    // The next ask reads the row.
    assert_eq!(
        survey(
            &scene.store,
            &scene.other_id,
            &others,
            &no_run_for_the_probe
        ),
        Ok(Reading::RefusedAgain {
            by: scene.session_id.clone()
        })
    );
}

/// That holds a session only for one this process knew to be working. A
/// `running` row with a resume prompt in it that a dead process left is
/// nobody's probe: it is not waited for, however long it stays `running`.
#[test]
fn a_running_row_a_dead_process_left_mid_resume_is_not_waited_for() {
    let scene = Scene::new();
    let resume = scene.resume();
    record_prompt_error(&scene.store, &scene.other_id, AUTH_REQUIRED_CODE);
    let left_behind = running_session(&scene.store, "claude").id;
    tool_call(&scene.store, &left_behind);
    record_prompt_error(&scene.store, &left_behind, AUTH_REQUIRED_CODE);
    local()
        .store_prompt(&scene.store, &left_behind)
        .expect("prompt row");

    assert_eq!(
        survey(&scene.store, &scene.session_id, &resume, &|id| {
            id != left_behind
        }),
        Ok(probe(1))
    );
}

/// What does still hand the probe on without limit: a probe its user
/// stopped, which found nothing out and failed at nothing. And what
/// outweighs a failed probe: another session's answer since.
#[test]
fn a_stopped_probe_is_replaced_and_an_answer_outweighs_a_failed_one() {
    let scene = Scene::new();
    let others = scene.refuse_the_other();
    assert_eq!(scene.reading(), probe(1));
    local()
        .store_prompt(&scene.store, &scene.session_id)
        .expect("prompt row");

    scene
        .store
        .update_session_status(&scene.session_id, SessionStatus::Cancelled, None, None)
        .expect("the probe is stopped");
    assert_eq!(scene.others_reading(&others), probe(1));

    fail_run(&scene.store, &scene.session_id, SPAWN_FAILED);
    assert_eq!(
        scene.others_reading(&others),
        probe_after(1, &scene.session_id)
    );
    let started = running_session(&scene.store, "claude");
    tool_call(&scene.store, &started.id);
    assert_eq!(scene.others_reading(&others), seen_working(&started.id));
}

/// Every store reader held on a thread of its own, as long reads hold
/// them on a loaded machine, until released (or dropped), and for
/// `at_most` whatever happens: a read made meanwhile waits that long.
struct HeldReaders {
    release: std::sync::mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HeldReaders {
    fn hold(store: &Arc<Store>, at_most: Duration) -> Self {
        let (holding, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let store = Arc::clone(store);
        let thread = std::thread::spawn(move || {
            let readers = store.hold_readers();
            holding.send(()).expect("the test waits");
            let _ = released.recv_timeout(at_most);
            drop(readers);
        });
        held.recv().expect("the readers are held");
        Self {
            release,
            thread: Some(thread),
        }
    }
}

impl Drop for HeldReaders {
    fn drop(&mut self) {
        let _ = self.release.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How long the readers are held in the tests below, and how soon the
/// confirmation has to have ended for it not to have waited for them.
const READERS_HELD: Duration = Duration::from_secs(8);
const NOT_HELD_UP: Duration = Duration::from_secs(3);

/// A Stop while an ask waits for a store reader ends the confirmation at
/// once: the read is on the blocking pool, and is given up. Made on the
/// session's thread, it kept the run from its Stop until a reader came
/// free, which took 10 to 24 s on 2026-12-02.
#[tokio::test]
async fn a_stop_ends_an_ask_that_is_waiting_for_a_store_reader() {
    let scene = Scene::new();
    let resume = scene.resume();
    let mut resumes = local();
    let cancel = CancellationToken::new();
    let held = HeldReaders::hold(&scene.store, READERS_HELD);
    let asked_at = std::time::Instant::now();
    let stop = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    };

    let (confirmed, ()) = tokio::join!(
        resumes.confirm(&scene.store, &scene.session_id, &resume, |_| true, &cancel),
        stop
    );
    let took = asked_at.elapsed();

    assert_eq!(confirmed, Confirmed::Stopped);
    assert!(
        took < NOT_HELD_UP,
        "the Stop waited {took:?} for a store reader"
    );
    drop(held);
    assert!(scene.has_its_resume(&scene.session_id));
}

/// The time to ask runs out on an ask that is waiting for a store reader:
/// the session fails once the time for the last ask's read is up, with
/// nothing spent, and not when the store gets round to answering.
#[tokio::test]
async fn the_time_to_ask_runs_out_on_an_ask_that_is_waiting_for_a_store_reader() {
    let scene = Scene::new();
    let others = scene.refuse_the_other();
    let within = Duration::from_millis(400);
    let last_read = Duration::from_millis(300);
    let mut resumes = local().with_asking(Asking {
        every: Duration::from_millis(50),
        within,
        last_read,
    });
    let held = HeldReaders::hold(&scene.store, READERS_HELD);
    let asked_at = std::time::Instant::now();

    let confirmed = scene
        .confirm_for(&scene.other_id, &mut resumes, &others)
        .await;
    let took = asked_at.elapsed();

    assert_eq!(confirmed, Confirmed::Declined);
    assert!(took >= within + last_read, "it asked for {took:?}");
    assert!(
        took < NOT_HELD_UP,
        "the session waited {took:?} for a store reader"
    );
    drop(held);
    assert!(scene.has_its_resume(&scene.other_id));
}

/// Every read an ask makes is made on the blocking pool, in the lane of
/// reads somebody is waiting on, and none on the session's thread.
#[tokio::test]
async fn an_ask_reads_the_store_on_the_blocking_pool() {
    let scene = Scene::new();
    let others = scene.refuse_the_other();
    local()
        .store_prompt(&scene.store, &scene.session_id)
        .expect("prompt row");
    fail_run(&scene.store, &scene.session_id, LOAD_REFUSED);
    let watcher = scene.store.watch_calls();

    // The running rows, the transcripts, and how the resumed session's run
    // ended: every read an ask can make.
    assert_eq!(
        scene
            .confirm_for(&scene.other_id, &mut local(), &others)
            .await,
        Confirmed::Declined
    );

    let calls = watcher.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    for call in &calls {
        assert!(call.on_blocking_pool && !call.in_async_task, "{call:?}");
        assert!(!call.write && !call.background_lane, "{call:?}");
    }
}

/// Only one session is the probe, whichever asks first: the one refused
/// second never reads itself as it while the first waits or is being
/// resumed, and the first reads itself as it only while every other
/// session was refused.
#[test]
fn the_session_refused_second_is_never_the_probe_while_the_first_may_be() {
    let scene = Scene::new();
    let others = scene.refuse_the_other();
    let third = running_session(&scene.store, "claude");

    // A third session still working: nobody finds out yet.
    assert_eq!(scene.reading(), still_working(1));
    assert_eq!(scene.others_reading(&others), still_working(1));

    // Refused too, last: the first is the probe for all three.
    record_prompt_error(&scene.store, &third.id, AUTH_REQUIRED_CODE);
    assert_eq!(scene.reading(), probe(2));
    assert_eq!(scene.others_reading(&others), following(&scene.session_id));

    // The first stopped by its user while it waited: the next in line.
    scene
        .store
        .update_session_status(&scene.session_id, SessionStatus::Cancelled, None, None)
        .expect("the first session is stopped");
    assert_eq!(scene.others_reading(&others), probe(2));
}

/// The asking is bounded: a session that waits on a probe which never
/// gets as far as an answer or a refusal is failed two minutes after its
/// own wait, with nothing spent.
#[tokio::test(start_paused = true)]
async fn a_session_that_hears_nothing_from_the_probe_fails_when_its_time_to_ask_runs_out() {
    let scene = Scene::new();
    let others = scene.refuse_the_other();
    let mut others_resumes = local();
    let asked_at = tokio::time::Instant::now();

    let confirmed = scene
        .confirm_for(&scene.other_id, &mut others_resumes, &others)
        .await;

    assert_eq!(confirmed, Confirmed::Declined);
    assert_eq!(asked_at.elapsed(), Duration::from_secs(120));
    assert!(scene.has_its_resume(&scene.other_id));

    // The bound is the run's to set. The last ask begins as the time runs
    // out, at 10 s here, and the session fails on it: an answer recorded
    // at 11 s comes too late.
    let brief = Asking {
        every: Duration::from_secs(4),
        within: Duration::from_secs(10),
        last_read: Duration::from_secs(2),
    };
    let asked_at = tokio::time::Instant::now();
    let late = async {
        tokio::time::sleep(Duration::from_secs(11)).await;
        tool_call(&scene.store, &scene.session_id);
    };
    let mut asking = local().with_asking(brief);
    let (confirmed, ()) = tokio::join!(
        async {
            let confirmed = scene
                .confirm_for(&scene.other_id, &mut asking, &others)
                .await;
            (confirmed, asked_at.elapsed())
        },
        late
    );
    assert_eq!(confirmed, (Confirmed::Declined, Duration::from_secs(10)));
    assert!(scene.has_its_resume(&scene.other_id));

    // The same answer in time for an ask resumes the session at it.
    let asked_at = tokio::time::Instant::now();
    assert_eq!(
        scene
            .confirm_for(&scene.other_id, &mut local().with_asking(brief), &others)
            .await,
        Confirmed::Resume { probe: false }
    );
    assert_eq!(asked_at.elapsed(), Duration::ZERO);
}

/// The last ask begins as the time to ask runs out, not `every` before
/// it, so the probe's fresh agent has all of that time to be answered: an
/// answer recorded after the ask before the last, at 118 s of 120 s here,
/// is read, and the session is resumed on it. The ask at 115 s used to be
/// the last, and the session failed at 120 s without reading again.
#[tokio::test(start_paused = true)]
async fn an_answer_recorded_in_the_last_interval_is_read_by_the_last_ask() {
    let scene = Scene::new();
    let others = scene.refuse_the_other();
    local()
        .store_prompt(&scene.store, &scene.session_id)
        .expect("prompt row");
    let mut others_resumes = local();
    let asked_at = tokio::time::Instant::now();
    let answered = async {
        tokio::time::sleep(Duration::from_secs(118)).await;
        assert_eq!(scene.others_reading(&others), resuming(&scene.session_id));
        tool_call(&scene.store, &scene.session_id);
    };

    let (confirmed, ()) = tokio::join!(
        scene.confirm_for(&scene.other_id, &mut others_resumes, &others),
        answered
    );

    assert_eq!(confirmed, Confirmed::Resume { probe: false });
    assert_eq!(asked_at.elapsed(), Asking::DEFAULT.within);
    assert_eq!(
        others_resumes.judge(&scene.store, &scene.other_id, scene.turn(), |_| true),
        Verdict::Declined(Declined::AlreadyResumed)
    );
}

/// An ask that began before the time to ask ran out and is still waiting
/// for a store reader when it does is not given up there: it has the last
/// read's allowance, and what it reads counts. Here every reader is held
/// for a second, the time to ask is a fifth of that, and the answer the
/// first ask finally reads resumes the session.
#[tokio::test]
async fn an_ask_that_outlasts_the_time_to_ask_has_the_last_reads_allowance() {
    let scene = Scene::new();
    let resume = scene.resume();
    tool_call(&scene.store, &scene.other_id);
    let within = Duration::from_millis(200);
    let mut resumes = local().with_asking(Asking {
        every: Duration::from_millis(50),
        within,
        last_read: READERS_HELD,
    });
    let held_for = Duration::from_secs(1);
    let held = HeldReaders::hold(&scene.store, held_for);
    let asked_at = std::time::Instant::now();

    let confirmed = scene.confirm(&mut resumes, &resume).await;
    let took = asked_at.elapsed();

    assert_eq!(confirmed, Confirmed::Resume { probe: false });
    assert!(took >= held_for, "the read came back after {took:?}");
    drop(held);
}

/// A Stop, or a quit, ends the asking as it ends the wait before it: at
/// once, with nothing spent and no prompt row.
#[tokio::test(start_paused = true)]
async fn a_stop_ends_the_asking_at_once_with_nothing_spent() {
    let scene = Scene::new();
    let resume = scene.resume();
    let mut resumes = local();
    let cancel = CancellationToken::new();
    let asked_at = tokio::time::Instant::now();
    let stop = async {
        tokio::time::sleep(Duration::from_secs(7)).await;
        cancel.cancel();
    };

    let (confirmed, ()) = tokio::join!(
        resumes.confirm(&scene.store, &scene.session_id, &resume, |_| true, &cancel),
        stop
    );

    assert_eq!(confirmed, Confirmed::Stopped);
    assert_eq!(asked_at.elapsed(), Duration::from_secs(7));
    assert!(scene.has_its_resume(&scene.session_id));

    // A session already stopped is not resumed even on evidence.
    tool_call(&scene.store, &scene.other_id);
    assert_eq!(
        resumes
            .confirm(&scene.store, &scene.session_id, &resume, |_| true, &cancel)
            .await,
        Confirmed::Stopped
    );
    assert!(scene.has_its_resume(&scene.session_id));
}
