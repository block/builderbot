use std::path::Path;
use std::time::Duration;

use serde_json::json;

use super::*;
use crate::store::{Branch, Project, Session, SessionStatus};

const PROMPT_ERROR: &str = "ACP authentication is required to run the prompt. Sign this \
     agent in, then retry.";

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
    assert_eq!(reading(), Ok(Reading::Probe { refused: 1 }));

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

    assert_eq!(scene.reading(), Reading::Probe { refused: 1 });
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
/// credential there refuses a signed-out user), or it never starts. The
/// driver stores a prompt error only for a refused prompt, so the probe's
/// transcript ends at its resume prompt, and its run fails. The sessions
/// that waited for it fail at their next ask and none of them takes its
/// place: the cluster's one launch has been made.
#[tokio::test(start_paused = true)]
async fn a_probe_whose_run_fails_before_its_agent_is_answered_is_not_replaced() {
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
        let resuming = Reading::Unsettled(cluster::Unsettled::Resuming {
            session_id: scene.session_id.clone(),
        });
        assert_eq!(scene.others_reading(&others), resuming);
        assert_eq!(ask(&scene.store, &third.id, &thirds), resuming);
        // The setup failed: the run's error, and no row in the transcript.
        scene
            .store
            .update_session_status(
                &scene.session_id,
                SessionStatus::Error,
                Some("ACP authentication is required to load the session"),
                None,
            )
            .expect("the probe's run fails");
    };
    let (confirmed, ()) = tokio::join!(
        scene.confirm_for(&scene.other_id, &mut others_resumes, &others),
        probe
    );

    // Its first ask after the probe's run failed, with nothing started.
    assert_eq!(confirmed, Confirmed::Declined);
    assert_eq!(asked_at.elapsed(), Duration::from_secs(10));
    let found_nothing = Reading::ResumeFailed {
        by: scene.session_id.clone(),
    };
    assert_eq!(scene.others_reading(&others), found_nothing);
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
    assert_eq!(ask(&scene.store, &third.id, &thirds), found_nothing);
    scene
        .store
        .update_session_status(&scene.other_id, SessionStatus::Error, Some("refused"), None)
        .expect("the second session fails");
    assert_eq!(ask(&scene.store, &third.id, &thirds), found_nothing);
    assert_eq!(
        scene.confirm_for(&third.id, &mut local(), &thirds).await,
        Confirmed::Declined
    );
}

/// What does still hand the probe on: a probe its user stopped, which
/// found nothing out and failed at nothing. And what outweighs a failed
/// probe: another session's answer since.
#[test]
fn a_stopped_probe_is_replaced_and_an_answer_outweighs_a_failed_one() {
    let scene = Scene::new();
    let others = scene.refuse_the_other();
    assert_eq!(scene.reading(), Reading::Probe { refused: 1 });
    local()
        .store_prompt(&scene.store, &scene.session_id)
        .expect("prompt row");

    scene
        .store
        .update_session_status(&scene.session_id, SessionStatus::Cancelled, None, None)
        .expect("the probe is stopped");
    assert_eq!(scene.others_reading(&others), Reading::Probe { refused: 1 });

    scene
        .store
        .update_session_status(&scene.session_id, SessionStatus::Error, Some("x"), None)
        .expect("the probe's run fails");
    assert_eq!(
        scene.others_reading(&others),
        Reading::ResumeFailed {
            by: scene.session_id.clone()
        }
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

/// The time to ask runs out on an ask that is waiting for a store reader
/// as it does between asks: the session fails then, with nothing spent,
/// and not when the store gets round to answering.
#[tokio::test]
async fn the_time_to_ask_runs_out_on_an_ask_that_is_waiting_for_a_store_reader() {
    let scene = Scene::new();
    let others = scene.refuse_the_other();
    let within = Duration::from_millis(400);
    let mut resumes = local().with_asking(Asking {
        every: Duration::from_millis(50),
        within,
    });
    let held = HeldReaders::hold(&scene.store, READERS_HELD);
    let asked_at = std::time::Instant::now();

    let confirmed = scene
        .confirm_for(&scene.other_id, &mut resumes, &others)
        .await;
    let took = asked_at.elapsed();

    assert_eq!(confirmed, Confirmed::Declined);
    assert!(took >= within, "it asked for {took:?}");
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
    scene
        .store
        .update_session_status(&scene.session_id, SessionStatus::Error, Some("x"), None)
        .expect("the probe's run fails");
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
    assert_eq!(scene.reading(), Reading::Probe { refused: 2 });
    assert_eq!(scene.others_reading(&others), following(&scene.session_id));

    // The first stopped by its user while it waited: the next in line.
    scene
        .store
        .update_session_status(&scene.session_id, SessionStatus::Cancelled, None, None)
        .expect("the first session is stopped");
    assert_eq!(scene.others_reading(&others), Reading::Probe { refused: 2 });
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

    // The bound is the run's to set. The last ask is the last to begin
    // before it: at 8 s here, so an answer recorded at 9 s comes too late,
    // and the session fails at 10 s.
    let brief = Asking {
        every: Duration::from_secs(4),
        within: Duration::from_secs(10),
    };
    let asked_at = tokio::time::Instant::now();
    let late = async {
        tokio::time::sleep(Duration::from_secs(9)).await;
        tool_call(&scene.store, &scene.session_id);
    };
    let mut asking = local().with_asking(brief);
    let (confirmed, ()) = tokio::join!(
        scene.confirm_for(&scene.other_id, &mut asking, &others),
        late
    );
    assert_eq!(confirmed, Confirmed::Declined);
    assert_eq!(asked_at.elapsed(), Duration::from_secs(10));
    assert!(scene.has_its_resume(&scene.other_id));

    // The same answer in time for that ask resumes the session at it.
    let asked_at = tokio::time::Instant::now();
    assert_eq!(
        scene
            .confirm_for(&scene.other_id, &mut local().with_asking(brief), &others)
            .await,
        Confirmed::Resume { probe: false }
    );
    assert_eq!(asked_at.elapsed(), Duration::ZERO);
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
