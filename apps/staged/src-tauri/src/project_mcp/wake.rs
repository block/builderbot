//! `wake_when_repo_sessions_end`: how a project session asks Staged to
//! start a new turn in it when repo sessions it started have ended, so that
//! it can end its turn instead of polling them with `wait_for_repo_session`.
//!
//! The tool is a thin front for `session_wakeups::arm`, which owns the
//! semantics (the ownership check, the evaluate-and-arm transaction, replace
//! and clear). What is here is the tool's surface: its parameters, its
//! description, and the reply the agent acts on.

use rmcp::schemars;
use serde_json::{json, Value};

use crate::launch_resume::AnswerGate;
use crate::session_wakeups::arm::{arm, ArmOutcome, WakeupRequest, MAX_TARGETS};
use crate::session_wakeups::evaluate::{
    DEFAULT_CHECK_IN_MINUTES, MAX_CHECK_IN_MINUTES, MIN_CHECK_IN_MINUTES,
};
use crate::session_wakeups::message::TargetSummary;
use crate::store::{Store, WakeupMode};

use super::wakeup_target::target_for_handle;

/// The tool's description, as the agent reads it.
pub(super) const DESCRIPTION: &str = "Ask Staged to start a new turn in this session when repo \
sessions started by `start_repo_session` have ended, instead of waiting for them with \
`wait_for_repo_session`. Use it for any wait you expect to last more than a few minutes. Returns \
immediately. Pass the `repo_session_id` handles to wait on; `mode` `\"all\"` (the default) wakes \
this session when every one of them has ended, `\"any\"` when the first one has. A session has \
ended when it is completed, cancelled, or failed. If the reply says `armed: true`, publish your \
note so far with `write_note` (say in it which sessions are still running), reply \"Done\", and \
end your turn; do not keep calling `wait_for_repo_session`. Staged then starts a new turn here \
with a message saying how each session ended. If the sessions have already ended, the reply says \
`armed: false` with how each one ended and no new turn is started, so carry on in this turn. If \
they have not ended by the check-in time, Staged wakes this session anyway with their current \
states so you can decide what to do. One wake-up is kept per session: calling this again replaces \
the previous one, and an empty list cancels it. A wake-up is used up when it fires; call this \
again to wait on sessions that are still running. If the user stops this session or one of its \
turns fails, the wake-up is removed; call this again when you are resumed if you still need it. \
Calling it again is always safe. Only sessions this project session started can \
be waited on.";

/// Which of the listed sessions the wake-up waits for.
///
/// `Serialize` is for the schema: the generator writes a field's default
/// into it by serializing the value, and leaves it out when it cannot.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub(super) enum WakeMode {
    #[default]
    All,
    Any,
}

impl From<WakeMode> for WakeupMode {
    fn from(mode: WakeMode) -> Self {
        match mode {
            WakeMode::All => WakeupMode::All,
            WakeMode::Any => WakeupMode::Any,
        }
    }
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub(super) struct WakeWhenRepoSessionsEndParams {
    /// Handles returned by `start_repo_session` for the sessions to wait on, at most 32.
    /// An empty list cancels the wake-up this session has armed.
    #[schemars(length(max = MAX_TARGETS))]
    pub repo_session_ids: Vec<String>,
    /// `all` (the default) wakes this session when every listed session has ended.
    /// `any` wakes it when the first one has, and reports where the others have got to.
    #[serde(default)]
    pub mode: WakeMode,
    /// Minutes after which Staged wakes this session even if the sessions have not ended,
    /// with their states as they are then. Defaults to 240.
    /// A value outside 30 to 1440 is brought into that range.
    #[serde(default = "default_check_in_after_minutes")]
    #[schemars(range(min = MIN_CHECK_IN_MINUTES, max = MAX_CHECK_IN_MINUTES))]
    pub check_in_after_minutes: u32,
}

fn default_check_in_after_minutes() -> u32 {
    DEFAULT_CHECK_IN_MINUTES
}

/// The tool's body: arm, replace or clear the wake-up of `session_id`, the
/// project session making the call, and build the reply.
///
/// `Ok` is the reply's JSON; `Err` is the refusal as the agent reads it (a
/// handle that does not decode, a session the caller did not start, too many
/// sessions), after which nothing has changed. `gate` is the launch-resume
/// state, taken before the call (`launch_resume::answer_gate`).
pub(super) fn wake_when_repo_sessions_end(
    store: &Store,
    gate: &AnswerGate,
    session_id: &str,
    params: WakeWhenRepoSessionsEndParams,
    now: i64,
) -> Result<Value, String> {
    let targets = params
        .repo_session_ids
        .iter()
        .map(|repo_session_id| target_for_handle(repo_session_id))
        .collect::<Result<Vec<_>, _>>()?;
    let outcome = arm(
        store,
        gate,
        WakeupRequest {
            session_id: session_id.to_string(),
            mode: params.mode.into(),
            targets,
            check_in_after_minutes: Some(params.check_in_after_minutes),
        },
        now,
    )?;
    Ok(reply(outcome, now))
}

/// What the agent is told. Sessions are listed as the wake-up message lists
/// them (`TargetSummary::describe`), so "already ended" here and the message
/// of a later wake-up read the same.
///
/// The check-in is reported in minutes from now, as it was asked for and
/// after it was brought into range, not as a time: the agent has no clock
/// to compare a time with.
fn reply(outcome: ArmOutcome, now: i64) -> Value {
    let describe = |sessions: &[TargetSummary], ended: bool| -> Vec<String> {
        sessions
            .iter()
            .filter(|summary| summary.ended == ended)
            .map(|summary| summary.describe(now))
            .collect()
    };
    match outcome {
        ArmOutcome::Armed { wakeup, sessions } => {
            let check_in_after_minutes = wakeup
                .check_in_at
                .map(|check_in_at| (check_in_at - wakeup.created_at) / 60_000);
            let condition = match wakeup.mode {
                WakeupMode::All => "every session in `waiting_on` has ended",
                WakeupMode::Any => "the first session in `waiting_on` has ended",
            };
            let check_in = match check_in_after_minutes {
                Some(minutes) => {
                    format!(", or in {minutes} minutes to check in if that has not happened")
                }
                None => String::new(),
            };
            json!({
                "armed": true,
                "mode": wakeup.mode.as_str(),
                "waiting_on": describe(&sessions, false),
                "already_ended": describe(&sessions, true),
                "check_in_after_minutes": check_in_after_minutes,
                "message": format!(
                    "Wake-up armed. Staged will start a new turn in this session when \
                     {condition}{check_in}. Now publish your note so far with `write_note`, \
                     saying in it which sessions are still running, reply \"Done\", and end \
                     your turn. Do not call `wait_for_repo_session` to wait for them."
                ),
            })
        }
        ArmOutcome::AlreadySatisfied { sessions } => {
            let rest = if sessions.iter().any(|summary| !summary.ended) {
                " Some of the sessions listed have not ended: call this tool again with their \
                 handles if you want to be woken for them."
            } else {
                ""
            };
            json!({
                "armed": false,
                "reason": "already_satisfied",
                "sessions": sessions
                    .iter()
                    .map(|summary| summary.describe(now))
                    .collect::<Vec<_>>(),
                "message": format!(
                    "Nothing was armed and Staged will not start a new turn: the sessions you \
                     asked to be woken for have already ended, as listed in `sessions`. Carry on \
                     in this turn. To read a session's full result, call `wait_for_repo_session` \
                     with its handle; it returns at once for a session that has ended.{rest}"
                ),
            })
        }
        ArmOutcome::Cleared { was_armed } => json!({
            "armed": false,
            "reason": "cleared",
            "message": if was_armed {
                "The wake-up was cancelled. Staged will not start a new turn in this session \
                 when repo sessions end."
            } else {
                "No wake-up was armed, so there was nothing to cancel."
            },
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::wakeup_target::handle_for_target;
    use super::super::ProjectToolsHandler;
    use super::*;
    use crate::store::{
        self, CompletionReason, Session, SessionStatus, WakeupArtifactKind, WakeupTarget,
    };

    const NOW: i64 = 1_700_000_000_000;

    /// A project session mid-turn (it is the one calling the tool) in a
    /// project with one repo branch.
    struct Fixture {
        store: Store,
        branch: store::Branch,
        caller: Session,
    }

    fn fixture() -> Fixture {
        let store = Store::in_memory().unwrap();
        let project = store::Project::new("owner/widgets");
        store.create_project(&project).unwrap();
        let repo =
            store::ProjectRepo::new(&project.id, "owner/widgets", "fix-login", None).primary();
        store.create_project_repo(&repo).unwrap();
        let branch =
            store::Branch::new(&project.id, "fix-login", "main").with_project_repo(&repo.id);
        store.create_branch(&branch).unwrap();
        let caller = Session::new_running("Coordinate the work", Path::new("/tmp"));
        store.create_session(&caller).unwrap();
        Fixture {
            store,
            branch,
            caller,
        }
    }

    impl Fixture {
        /// A running note session started by `parent_id`, and its handle.
        fn child_of(&self, parent_id: &str) -> (Session, String) {
            let session = Session::new_running("Do the work", Path::new("/tmp"))
                .with_branch(&self.branch.id)
                .with_parent_session(parent_id);
            self.store.create_session(&session).unwrap();
            let note = store::Note::new(&self.branch.id, "Findings", "").with_session(&session.id);
            self.store.create_note(&note).unwrap();
            let handle = handle_for_target(&WakeupTarget {
                session_id: session.id.clone(),
                artifact_kind: WakeupArtifactKind::Note,
                artifact_id: note.id,
            })
            .unwrap();
            (session, handle)
        }

        fn child(&self) -> (Session, String) {
            self.child_of(&self.caller.id)
        }

        fn end(&self, session_id: &str, status: SessionStatus, reason: CompletionReason) {
            assert!(self
                .store
                .transition_from_running(session_id, status, None, Some(&reason))
                .unwrap());
        }

        fn complete(&self, session_id: &str) {
            self.end(
                session_id,
                SessionStatus::Completed,
                CompletionReason::TurnComplete,
            );
        }

        fn call(&self, handles: &[&str], mode: WakeMode, minutes: u32) -> Result<Value, String> {
            wake_when_repo_sessions_end(
                &self.store,
                &AnswerGate::all_answered(),
                &self.caller.id,
                WakeWhenRepoSessionsEndParams {
                    repo_session_ids: handles.iter().map(|handle| handle.to_string()).collect(),
                    mode,
                    check_in_after_minutes: minutes,
                },
                NOW,
            )
        }

        fn armed(&self) -> Option<store::SessionWakeup> {
            self.store.get_session_wakeup(&self.caller.id).unwrap()
        }

        fn armed_session_ids(&self) -> Vec<String> {
            self.armed()
                .map(|wakeup| {
                    wakeup
                        .targets
                        .into_iter()
                        .map(|target| target.session_id)
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    fn strings(value: &Value) -> Vec<&str> {
        value
            .as_array()
            .unwrap_or_else(|| panic!("expected an array, got {value}"))
            .iter()
            .map(|entry| entry.as_str().expect("a string entry"))
            .collect()
    }

    fn tool() -> rmcp::model::Tool {
        ProjectToolsHandler::tool_router()
            .get("wake_when_repo_sessions_end")
            .expect("the wake-up tool is registered")
            .clone()
    }

    #[test]
    fn the_schema_names_the_handles_the_mode_and_the_check_in() {
        let schema = serde_json::to_value(&*tool().input_schema).unwrap();
        assert_eq!(schema["required"], json!(["repo_session_ids"]));

        let handles = &schema["properties"]["repo_session_ids"];
        assert_eq!(handles["type"], "array");
        assert_eq!(handles["items"]["type"], "string");
        assert_eq!(handles["maxItems"], json!(MAX_TARGETS));
        assert!(handles["description"]
            .as_str()
            .unwrap()
            .contains("An empty list cancels the wake-up"));

        // `mode` is a reference to the enum's definition or the enum inline,
        // depending on the schema generator; either way the two values and
        // the default reach the agent.
        let text = schema.to_string();
        assert!(text.contains(r#""enum":["all","any"]"#), "{text}");
        assert_eq!(schema["properties"]["mode"]["default"], "all");

        let check_in = &schema["properties"]["check_in_after_minutes"];
        assert_eq!(check_in["type"], "integer");
        assert_eq!(check_in["minimum"], json!(MIN_CHECK_IN_MINUTES));
        assert_eq!(check_in["maximum"], json!(MAX_CHECK_IN_MINUTES));
        assert_eq!(check_in["default"], json!(DEFAULT_CHECK_IN_MINUTES));
    }

    #[test]
    fn the_description_tells_the_agent_to_end_its_turn_and_not_to_poll() {
        let tool = tool();
        let description = tool.description.as_deref().expect("a description");
        assert_eq!(description, DESCRIPTION);
        for phrase in [
            "start a new turn in this session",
            "Returns immediately",
            "more than a few minutes",
            "publish your note so far with `write_note`",
            "end your turn; do not keep calling `wait_for_repo_session`",
            "`armed: false`",
            "carry on in this turn",
            "calling this again replaces the previous one, and an empty list cancels it",
            "A wake-up is used up when it fires",
            "If the user stops this session or one of its turns fails, the wake-up is removed",
            "call this again when you are resumed if you still need it",
            "Calling it again is always safe",
            "Only sessions this project session started can be waited on",
        ] {
            assert!(
                description.contains(phrase),
                "the description must say {phrase:?}: {description}"
            );
        }
    }

    #[test]
    fn arming_reports_what_is_waited_on_and_what_has_already_ended() {
        let f = fixture();
        let (done, done_handle) = f.child();
        let (busy, busy_handle) = f.child();
        f.complete(&done.id);

        let reply = f
            .call(&[&done_handle, &busy_handle], WakeMode::All, 240)
            .unwrap();

        assert_eq!(reply["armed"], true);
        assert_eq!(reply["mode"], "all");
        let waiting_on = strings(&reply["waiting_on"]);
        assert_eq!(waiting_on.len(), 1);
        assert!(
            waiting_on[0].starts_with(&format!("`{busy_handle}` (note in owner/widgets): running")),
            "{waiting_on:?}"
        );
        let already_ended = strings(&reply["already_ended"]);
        assert_eq!(already_ended.len(), 1);
        assert!(
            already_ended[0].starts_with(&format!(
                "`{done_handle}` (note in owner/widgets): completed"
            )),
            "{already_ended:?}"
        );
        assert_eq!(reply["check_in_after_minutes"], 240);
        let message = reply["message"].as_str().unwrap();
        assert!(message.contains("every session in `waiting_on` has ended"));
        assert!(message.contains("in 240 minutes to check in"));
        assert!(message.contains("publish your note so far with `write_note`"));
        assert!(message.contains("end your turn"));
        assert!(message.contains("Do not call `wait_for_repo_session` to wait for them"));

        let wakeup = f.armed().expect("a wake-up is armed");
        assert_eq!(wakeup.mode, WakeupMode::All);
        assert_eq!(f.armed_session_ids(), vec![done.id, busy.id]);
        assert_eq!(wakeup.check_in_at, Some(NOW + 240 * 60_000));
    }

    #[test]
    fn the_reply_reports_the_check_in_it_will_keep() {
        let f = fixture();
        let (_child, handle) = f.child();

        let reply = f.call(&[&handle], WakeMode::Any, 5).unwrap();

        assert_eq!(reply["mode"], "any");
        assert_eq!(
            reply["check_in_after_minutes"],
            json!(MIN_CHECK_IN_MINUTES),
            "a check-in below the floor is raised to it, and the agent is told"
        );
        let message = reply["message"].as_str().unwrap();
        assert!(message.contains("the first session in `waiting_on` has ended"));
        assert!(message.contains(&format!("in {MIN_CHECK_IN_MINUTES} minutes")));
    }

    #[test]
    fn a_session_the_caller_did_not_start_is_refused() {
        let f = fixture();
        let (_mine, my_handle) = f.child();
        let other = Session::new_running("Another project", Path::new("/tmp"));
        f.store.create_session(&other).unwrap();
        let (_theirs, their_handle) = f.child_of(&other.id);
        f.call(&[&my_handle], WakeMode::All, 240).unwrap();
        let earlier = f.armed();

        let error = f
            .call(&[&my_handle, &their_handle], WakeMode::All, 240)
            .unwrap_err();

        assert!(
            error.contains(&their_handle) && error.contains("was not started by this session"),
            "{error}"
        );
        assert!(!error.contains(&my_handle), "{error}");
        // Refused whole: the wake-up armed earlier is untouched.
        assert_eq!(f.armed(), earlier);
    }

    #[test]
    fn a_handle_that_does_not_decode_is_refused_before_anything_changes() {
        let f = fixture();
        let (_child, handle) = f.child();
        f.call(&[&handle], WakeMode::All, 240).unwrap();
        let earlier = f.armed();

        let error = f
            .call(&[&handle, "session-123"], WakeMode::All, 240)
            .unwrap_err();

        assert!(error.contains("Invalid repo_session_id"), "{error}");
        assert_eq!(f.armed(), earlier);
    }

    #[test]
    fn sessions_that_have_already_ended_are_answered_in_the_same_turn() {
        let f = fixture();
        let (first, first_handle) = f.child();
        let (second, second_handle) = f.child();
        let (_third, third_handle) = f.child();
        // A wake-up from earlier in the turn, which this call replaces.
        f.call(&[&third_handle], WakeMode::All, 240).unwrap();
        f.complete(&first.id);
        f.end(&second.id, SessionStatus::Error, CompletionReason::Crashed);

        let reply = f
            .call(&[&first_handle, &second_handle], WakeMode::All, 240)
            .unwrap();

        assert_eq!(reply["armed"], false);
        assert_eq!(reply["reason"], "already_satisfied");
        let sessions = strings(&reply["sessions"]);
        assert_eq!(sessions.len(), 2);
        assert!(
            sessions[0].starts_with(&format!(
                "`{first_handle}` (note in owner/widgets): completed, reason `turn_complete`"
            )),
            "{sessions:?}"
        );
        assert!(
            sessions[1].starts_with(&format!(
                "`{second_handle}` (note in owner/widgets): failed, reason `crashed`"
            )),
            "{sessions:?}"
        );
        let message = reply["message"].as_str().unwrap();
        assert!(message.contains("Staged will not start a new turn"));
        assert!(message.contains("Carry on in this turn"));
        assert!(!message.contains("have not ended"), "{message}");
        // Nothing is armed: not this request, and not the one it replaced.
        assert_eq!(f.armed(), None);
    }

    #[test]
    fn an_any_request_already_met_points_at_the_sessions_still_running() {
        let f = fixture();
        let (done, done_handle) = f.child();
        let (_busy, busy_handle) = f.child();
        f.complete(&done.id);

        let reply = f
            .call(&[&done_handle, &busy_handle], WakeMode::Any, 240)
            .unwrap();

        assert_eq!(reply["reason"], "already_satisfied");
        assert_eq!(strings(&reply["sessions"]).len(), 2);
        assert!(reply["message"]
            .as_str()
            .unwrap()
            .contains("call this tool again with their handles"));
        assert_eq!(f.armed(), None);
    }

    #[test]
    fn calling_again_replaces_the_wake_up() {
        let f = fixture();
        let (_first, first_handle) = f.child();
        let (second, second_handle) = f.child();
        f.call(&[&first_handle], WakeMode::All, 240).unwrap();

        let reply = f.call(&[&second_handle], WakeMode::Any, 60).unwrap();

        assert_eq!(reply["armed"], true);
        let wakeup = f.armed().expect("a wake-up is armed");
        assert_eq!(wakeup.mode, WakeupMode::Any);
        assert_eq!(f.armed_session_ids(), vec![second.id]);
        assert_eq!(wakeup.check_in_at, Some(NOW + 60 * 60_000));
    }

    #[test]
    fn an_empty_list_cancels_the_wake_up() {
        let f = fixture();
        let (_child, handle) = f.child();
        f.call(&[&handle], WakeMode::All, 240).unwrap();

        let reply = f.call(&[], WakeMode::All, 240).unwrap();
        assert_eq!(reply["armed"], false);
        assert_eq!(reply["reason"], "cleared");
        assert!(reply["message"]
            .as_str()
            .unwrap()
            .contains("The wake-up was cancelled"));
        assert_eq!(f.armed(), None);

        let again = f.call(&[], WakeMode::All, 240).unwrap();
        assert_eq!(again["reason"], "cleared");
        assert!(again["message"]
            .as_str()
            .unwrap()
            .contains("No wake-up was armed"));
    }

    /// The handler holds a concrete app handle and cannot be driven under
    /// the mock runtime, so that the tool reaches the body above, with the
    /// caller's own session id, and tells clients afterwards is pinned by
    /// source text.
    #[test]
    fn the_tool_arms_for_the_calling_session_and_tells_clients() {
        let source = include_str!("../project_mcp.rs");
        let start = "async fn wake_when_repo_sessions_end(";
        let body = &source[source.find(start).expect(start)..];
        let end = "#[tool(";
        let body = &body[..body.find(end).expect(end)];
        for needle in [
            "crate::launch_resume::answer_gate(&handler.app_handle)",
            "wake::wake_when_repo_sessions_end(",
            "&handler.parent_session_id,",
            "crate::session_wakeups::changed::emit_changed(",
        ] {
            assert!(
                body.contains(needle),
                "the `wake_when_repo_sessions_end` tool must contain `{needle}`"
            );
        }
    }
}
