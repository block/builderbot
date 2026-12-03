//! Resuming a turn the agent ended with `auth_required`, once.
//!
//! An agent that answers `session/prompt` with ACP `auth_required` fails its
//! session: "ACP authentication is required to run the prompt. Sign this
//! agent in, then retry." That is right for an agent that is signed out. It
//! is wrong for what happened on 2026-12-02, when nine sessions failed that
//! way, eight of them inside three minutes, minutes into turns that had been
//! working, with the user signed in throughout. The agent's processes share
//! one credential, and a token refresh or keychain read failed for several
//! of them at once on an overloaded machine. Nothing was wrong that a
//! minute's wait did not fix.
//!
//! So such a failure is taken as transient, and the turn is resumed, when
//! all of this holds ([`AuthResumes::judge`]):
//!
//! - The agent answered `session/prompt` with `auth_required`: the driver's
//!   flag that the prompt failed on the agent's own answer
//!   (`acp_client::SessionSettled::prompt_failed`), and code `-32000` on the
//!   prompt error the session row stores. Both are structured. An
//!   `auth_required` during setup (`session/new`, `session/load`,
//!   `authenticate`) never sets the flag, and fails the session as before.
//! - The turn was under way: since its connection began, the agent reached
//!   its model provider (`Store::session_reached_provider_since`). An agent
//!   refused on a turn's first request has shown nothing about its
//!   credential, and is most likely signed out; the user should hear that
//!   at once, not after a wait.
//! - The clustering condition: another session of the same agent is still
//!   working. That is a `running` row with the same provider, on this
//!   machine, that this process has a run for. A session waiting out its own
//!   resume counts, so the sessions of one credential event see each other.
//! - The credential has been seen to work since ([`AuthResumes::confirm`],
//!   asked once the wait is over): another session of the agent on this
//!   machine was answered by its provider after this turn failed. The
//!   clustering condition cannot tell a refresh that failed for a moment
//!   from a sign-out, which also fails every session that is mid-turn, and
//!   someone who always has several sessions running would have every
//!   sign-out answered with a second agent. A `running` row shows only that
//!   a session has not failed yet. A tool call or a finished turn recorded
//!   after the failure shows the provider took the credential after it
//!   (`Store::first_session_answered_by_provider_since`). When every
//!   session fails together none records one, and each fails with the
//!   agent's error after its wait, with no agent started.
//! - The session has not been resumed this way before. The resume prompt is
//!   stored as a user row, and a session whose transcript holds one is not
//!   given a second, in this run or a later one. No state is kept beyond the
//!   transcript.
//! - The session is local, and the agent has a session to load.
//!
//! The resume is a turn of the same run, as a `write_note` follow-up is. The
//! run waits ([`AuthResumes::wait_before`], on `startup_backoff`'s 30 to
//! 60 s), asks [`AuthResumes::confirm`], stores [`AUTH_RESUME_PROMPT`] as
//! the turn's prompt row, and connects again with `session/load`. The failed
//! connection has settled by then and its agent process is gone, so the run
//! holds no setup slot and no agent while it waits. A Stop or a quit ends
//! the wait at once and the run ends cancelled, with no prompt row written
//! and no agent started. The row stays `running` throughout. A resume that
//! is not confirmed is not spent: the session fails with the agent's error,
//! as it would have with no wait, and a later run of it may still be
//! resumed.
//!
//! A second `auth_required`, on the resumed turn or any later one, is the
//! session's error, with the message it has always had.

use acp_client::AgentRunOutcome;
use tokio_util::sync::CancellationToken;

use super::startup_backoff::{BackoffEnd, RetryBackoff};
use crate::store::{MessageRole, Store};

/// The prompt that resumes a turn cut off by a transient `auth_required`.
///
/// Stored as a plain user row, which is also how a session is known to have
/// been resumed this way already. The app keeps a resume prompt out of a
/// session's live subtitle by matching its text, so this is repeated in
/// `stagedResumePrompts.ts`; `stagedResumePrompts.test.ts` reads this file
/// and fails when the two differ. `woken_note::is_resume_prompt` lists it
/// too: the turn it carries on owes what the turn that was cut off owed.
pub(crate) const AUTH_RESUME_PROMPT: &str = "Your previous turn was cut off by an authentication \
     error before it finished. Check the state of your work, then continue where you left off.";

/// The JSON-RPC code of ACP `auth_required`.
const AUTH_REQUIRED_CODE: i64 = -32000;

/// How one connection's turn ended, as far as a resume cares.
#[derive(Debug, Clone, Copy)]
pub(super) struct EndedTurn<'a> {
    pub(super) result: &'a Result<AgentRunOutcome, String>,
    /// The driver's flag that the agent answered the prompt with an error
    /// (`acp_client::SessionSettled::prompt_failed`).
    pub(super) prompt_failed: bool,
    /// When the turn's connection began (`store::now_timestamp`).
    pub(super) began_at: i64,
    /// When it settled, which for a failed turn is when it failed.
    pub(super) ended_at: i64,
    /// A Stop, a quit or a reattached turn: not a failure to resume from.
    pub(super) ruled_out: bool,
}

/// A resume to make once the wait is over and [`AuthResumes::confirm`]
/// agrees: load `agent_session_id` and send [`AUTH_RESUME_PROMPT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AuthResume {
    pub(super) agent_session_id: String,
    /// The agent whose sessions share the credential.
    pub(super) provider: String,
    /// The other sessions of the agent that were still working when the
    /// turn failed, oldest first.
    pub(super) others_working: Vec<String>,
    /// When the turn failed (`store::now_timestamp`).
    pub(super) failed_at: i64,
}

/// Why a turn that ended on `auth_required` is not resumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Declined {
    /// The agent runs on a workstation, with a credential of its own.
    RemoteSession,
    /// The session was resumed this way once already.
    AlreadyResumed,
    /// The agent had not reached its provider in the turn.
    TurnNotUnderWay,
    /// No other session of the agent is working.
    NoOtherSessionWorking,
    /// None of the agent's other sessions was answered by its provider
    /// between the turn's failure and the end of the wait.
    CredentialNotSeenWorking,
    /// The agent has no stored session to load.
    NoAgentSession,
    /// The store could not answer one of the questions above.
    StoreUnread,
}

impl Declined {
    fn describe(self) -> &'static str {
        match self {
            Self::RemoteSession => "the agent runs on a remote workspace",
            Self::AlreadyResumed => "the session was already resumed once after auth_required",
            Self::TurnNotUnderWay => "the agent had not reached its provider in this turn",
            Self::NoOtherSessionWorking => "no other session of the agent is still working",
            Self::CredentialNotSeenWorking => {
                "no other session of the agent has been answered by its provider since the \
                 turn failed"
            }
            Self::NoAgentSession => "the agent has no stored session to load",
            Self::StoreUnread => "the store could not be read to decide",
        }
    }
}

/// What [`AuthResumes::judge`] made of an ended turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The turn did not end on the agent answering its prompt with
    /// `auth_required`, or ended under a Stop.
    NotAuthRequired,
    /// It did, and the session fails as it always has.
    Declined(Declined),
    /// It did, and the turn is resumed.
    Resume(AuthResume),
}

/// A run's resumes after `auth_required`: at most one.
#[derive(Debug)]
pub(super) struct AuthResumes {
    /// Whether the agent runs on a remote workspace.
    remote: bool,
    /// The run's configured provider, for a row that records none.
    fallback_provider: Option<String>,
    /// Whether this run has spent its resume ([`Self::confirm`]). The
    /// transcript says the same once the prompt row is stored.
    resumed: bool,
    /// How long the resume waits first.
    backoff: RetryBackoff,
}

impl AuthResumes {
    pub(super) fn for_run(remote: bool, fallback_provider: Option<&str>) -> Self {
        Self {
            remote,
            fallback_provider: fallback_provider.map(str::to_string),
            resumed: false,
            backoff: RetryBackoff::DEFAULT,
        }
    }

    /// Wait `backoff` before the resume, in place of
    /// [`RetryBackoff::DEFAULT`].
    #[cfg(test)]
    pub(super) fn with_backoff(mut self, backoff: RetryBackoff) -> Self {
        self.backoff = backoff;
        self
    }

    /// Whether `turn` ended on an `auth_required` that may be transient:
    /// everything the module docs ask for that can be read as the turn ends.
    /// What is left is [`Self::confirm`], after the wait. `is_running` says
    /// whether this process has a run for a session
    /// (`SessionRegistry::is_running`). Reads the store only for a turn that
    /// failed on the agent's answer to its prompt.
    pub(super) fn judge(
        &self,
        store: &Store,
        session_id: &str,
        turn: EndedTurn<'_>,
        is_running: impl Fn(&str) -> bool,
    ) -> Verdict {
        if turn.result.is_ok() || turn.ruled_out || !turn.prompt_failed {
            return Verdict::NotAuthRequired;
        }
        let session = match store.get_session(session_id) {
            Ok(Some(session)) => session,
            Ok(None) => return Verdict::NotAuthRequired,
            Err(e) => {
                log::warn!(
                    "Session {session_id}: could not read the session to see why its prompt \
                     failed ({e}); keeping the error"
                );
                return Verdict::NotAuthRequired;
            }
        };
        let code = session
            .provider_metadata
            .as_ref()
            .and_then(|metadata| metadata.pointer("/acp/promptError/code"))
            .and_then(serde_json::Value::as_i64);
        if code != Some(AUTH_REQUIRED_CODE) {
            return Verdict::NotAuthRequired;
        }

        if self.remote {
            return Verdict::Declined(Declined::RemoteSession);
        }
        let unread = |what: &str, e: crate::store::StoreError| {
            log::warn!("Session {session_id}: could not read {what} ({e})");
            Verdict::Declined(Declined::StoreUnread)
        };
        if self.resumed {
            return Verdict::Declined(Declined::AlreadyResumed);
        }
        match store.session_has_user_message(session_id, AUTH_RESUME_PROMPT) {
            Ok(false) => {}
            Ok(true) => return Verdict::Declined(Declined::AlreadyResumed),
            Err(e) => return unread("whether the session was resumed before", e),
        }
        match store.session_reached_provider_since(session_id, turn.began_at) {
            Ok(true) => {}
            Ok(false) => return Verdict::Declined(Declined::TurnNotUnderWay),
            Err(e) => return unread("whether the turn was under way", e),
        }
        let provider = session
            .provider
            .as_deref()
            .or(self.fallback_provider.as_deref());
        let Some(provider) = provider else {
            return Verdict::Declined(Declined::NoOtherSessionWorking);
        };
        let others_working: Vec<String> =
            match store.other_running_local_session_ids_of_provider(provider, session_id) {
                Ok(ids) => ids.into_iter().filter(|id| is_running(id)).collect(),
                Err(e) => return unread("the agent's other running sessions", e),
            };
        if others_working.is_empty() {
            return Verdict::Declined(Declined::NoOtherSessionWorking);
        }
        let Some(agent_session_id) =
            crate::session_commands::resumable_agent_session_id(session.agent_id.as_deref())
        else {
            return Verdict::Declined(Declined::NoAgentSession);
        };
        Verdict::Resume(AuthResume {
            agent_session_id,
            provider: provider.to_string(),
            others_working,
            failed_at: turn.ended_at,
        })
    }

    /// The other session that has shown the agent's credential works since
    /// the turn of `resume` failed: one the provider answered at or after
    /// the failure (`Store::first_session_answered_by_provider_since`).
    ///
    /// Asked about the sessions that were working when the turn failed,
    /// whatever became of them since (one that finished its turn in the
    /// wait was answered to its end), and about the agent's sessions
    /// running on this machine now, which adds one started during the wait:
    /// a first request that got through is the plainest sign there is. No
    /// run of this process has to stand behind a row here. A row recorded
    /// after the failure is evidence whoever wrote it.
    fn credential_seen_working(
        &self,
        store: &Store,
        session_id: &str,
        resume: &AuthResume,
    ) -> Result<String, Declined> {
        let unread = |what: &str, e: crate::store::StoreError| {
            log::warn!("Session {session_id}: could not read {what} ({e})");
            Declined::StoreUnread
        };
        let mut others = resume.others_working.clone();
        let running = store
            .other_running_local_session_ids_of_provider(&resume.provider, session_id)
            .map_err(|e| unread("the agent's other running sessions", e))?;
        for id in running {
            if !others.contains(&id) {
                others.push(id);
            }
        }
        store
            .first_session_answered_by_provider_since(&others, resume.failed_at)
            .map_err(|e| {
                unread(
                    "what the agent's other sessions did since the turn failed",
                    e,
                )
            })?
            .ok_or(Declined::CredentialNotSeenWorking)
    }

    /// The runner's decision once a connection's turn has ended:
    /// [`Self::judge`], logged. On `Some` the caller waits out
    /// [`Self::wait_before`] and asks [`Self::confirm`]; if that agrees it
    /// takes the prompt from [`Self::store_prompt`] and connects again to
    /// load the resume's agent session, and if not the turn's error stands.
    pub(super) fn after_turn(
        &mut self,
        store: &Store,
        session_id: &str,
        turn: EndedTurn<'_>,
        is_running: impl Fn(&str) -> bool,
    ) -> Option<AuthResume> {
        let error = turn.result.as_ref().err().map_or("", String::as_str);
        match self.judge(store, session_id, turn, is_running) {
            Verdict::NotAuthRequired => None,
            Verdict::Declined(why) => {
                log::info!(
                    "Session {session_id}: the agent answered the prompt with auth_required; \
                     not resuming the turn: {}",
                    why.describe()
                );
                None
            }
            Verdict::Resume(resume) => {
                log::warn!(
                    "Session {session_id}: the agent answered the prompt with auth_required \
                     in a turn that was under way, with {} other session(s) of the agent still \
                     working; waiting, then resuming the turn once if one of the agent's \
                     other sessions has shown its credential works meanwhile: {error}",
                    resume.others_working.len()
                );
                Some(resume)
            }
        }
    }

    /// Whether to make `resume` now that its wait is over: whether another
    /// session has shown the agent's credential works since the turn failed
    /// (see the module docs). `true` spends the session's one resume, and
    /// the caller stores the prompt row and connects. On `false` nothing is
    /// spent and no agent is started: the caller lets the turn's error
    /// stand, and the session fails with the message it would have had with
    /// no wait.
    pub(super) fn confirm(&mut self, store: &Store, session_id: &str, resume: &AuthResume) -> bool {
        match self.credential_seen_working(store, session_id, resume) {
            Ok(shown_by) => {
                log::info!(
                    "Session {session_id}: session {shown_by} was answered by the agent's \
                     provider after this session's turn failed with auth_required; resuming \
                     the turn"
                );
                self.resumed = true;
                true
            }
            Err(why) => {
                log::warn!(
                    "Session {session_id}: not resuming the turn its agent ended with \
                     auth_required: {}; the session fails with the agent's error",
                    why.describe()
                );
                false
            }
        }
    }

    /// Sit out the wait before the resume's connection (see
    /// `startup_backoff`), which `cancel`, the session's Stop, ends at once.
    ///
    /// Call it with the failed connection settled: the run then holds no
    /// setup slot and no agent process while it waits. On
    /// [`BackoffEnd::Stopped`] the caller makes no further connection; on
    /// [`BackoffEnd::Elapsed`] it asks [`Self::confirm`].
    pub(super) async fn wait_before(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> BackoffEnd {
        self.backoff
            .wait(
                session_id,
                cancel,
                "resuming the turn its agent ended with auth_required",
            )
            .await
    }

    /// Store the resume's prompt row and hand back the prompt to send. Once
    /// the row is in, the transcript says the session has had its resume.
    /// Called after the wait and [`Self::confirm`], so a run stopped while
    /// it waited, or one whose resume was not confirmed, leaves the
    /// transcript as the failed turn left it.
    pub(super) fn store_prompt(
        &self,
        store: &Store,
        session_id: &str,
    ) -> Result<&'static str, String> {
        store
            .add_session_message(session_id, MessageRole::User, AUTH_RESUME_PROMPT)
            .map_err(|e| format!("Failed to persist the auth_required resume prompt: {e}"))?;
        Ok(AUTH_RESUME_PROMPT)
    }
}

#[cfg(test)]
mod tests {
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
        store: Store,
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

    fn record_prompt_error(store: &Store, session_id: &str, code: i64) {
        store
            .merge_session_provider_metadata(
                session_id,
                &json!({ "acp": { "promptError": {
                    "code": code,
                    "message": "Authentication required",
                } } }),
            )
            .expect("prompt error");
    }

    impl Scene {
        fn new() -> Self {
            let store = Store::in_memory().expect("store");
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

        /// What the check after the wait finds.
        fn seen_working(&self) -> Result<String, Declined> {
            local().credential_seen_working(&self.store, &self.session_id, &self.resume())
        }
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
    #[test]
    fn a_second_auth_required_is_the_sessions_error() {
        let scene = Scene::new();
        let mut resumes = local();

        let first = resumes
            .after_turn(&scene.store, &scene.session_id, scene.turn(), |_| true)
            .expect("the first auth_required qualifies");
        tool_call(&scene.store, &scene.other_id);
        assert!(resumes.confirm(&scene.store, &scene.session_id, &first));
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

    /// The resume is made only on evidence: another session of the agent
    /// made a tool call after this turn failed, which its provider has to
    /// have answered for.
    #[test]
    fn a_resume_is_confirmed_by_another_session_answered_after_the_failure() {
        let scene = Scene::new();
        let resume = scene.resume();
        let mut resumes = local();
        tool_call(&scene.store, &scene.other_id);

        assert_eq!(scene.seen_working(), Ok(scene.other_id.clone()));
        assert!(resumes.confirm(&scene.store, &scene.session_id, &resume));
    }

    /// A sign-out fails every session that is mid-turn, and each sees the
    /// others `running`. None of them is answered again, so none is resumed:
    /// the other session here has not failed yet, or is waiting out a resume
    /// of its own, and its last tool call was before this turn failed.
    /// Nothing is spent. Once the user has signed in, a later run of the
    /// session can still be resumed.
    #[test]
    fn a_failure_no_other_session_was_answered_after_is_not_resumed() {
        let scene = Scene::new();
        let resume = scene.resume();
        let mut resumes = local();

        assert_eq!(
            scene.seen_working(),
            Err(Declined::CredentialNotSeenWorking)
        );
        assert!(!resumes.confirm(&scene.store, &scene.session_id, &resume));

        assert!(matches!(scene.judge(&resumes), Verdict::Resume(_)));
        assert!(!scene
            .store
            .session_has_user_message(&scene.session_id, AUTH_RESUME_PROMPT)
            .expect("read"));
        tool_call(&scene.store, &scene.other_id);
        assert!(resumes.confirm(&scene.store, &scene.session_id, &resume));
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
        acp_event(
            &scene.store,
            &scene.other_id,
            "prompt_error",
            json!({ "code": AUTH_REQUIRED_CODE, "message": "Authentication required" }),
        );

        assert_eq!(
            scene.seen_working(),
            Err(Declined::CredentialNotSeenWorking)
        );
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
            (
                "response_result",
                json!({ "type": "result", "subtype": "success", "is_error": false }),
            ),
        ] {
            let scene = Scene::new();
            acp_event(&scene.store, &scene.other_id, kind, content);

            assert_eq!(scene.seen_working(), Ok(scene.other_id.clone()), "{kind}");
        }
    }

    /// The session's own rows say nothing about whether it would be
    /// answered now.
    #[test]
    fn the_sessions_own_tool_call_does_not_confirm_its_resume() {
        let scene = Scene::new();
        tool_call(&scene.store, &scene.session_id);

        assert_eq!(
            scene.seen_working(),
            Err(Declined::CredentialNotSeenWorking)
        );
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
            local().credential_seen_working(&scene.store, &scene.session_id, &resume),
            Ok(scene.other_id.clone())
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
        let seen = || local().credential_seen_working(&scene.store, &scene.session_id, &resume);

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
        assert_eq!(seen(), Err(Declined::CredentialNotSeenWorking));

        let started = running_session(&scene.store, "claude");
        assert_eq!(seen(), Err(Declined::CredentialNotSeenWorking));
        tool_call(&scene.store, &started.id);
        assert_eq!(seen(), Ok(started.id));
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
}
