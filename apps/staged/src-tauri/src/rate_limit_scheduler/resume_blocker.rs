//! What keeps a paused session from resuming by itself: no agent session to
//! reload, or a tool call that may have been running when the turn stopped.
//!
//! The scheduler replays a session through `load_session`, and an agent that
//! is told to continue cannot know what became of a call it was in the
//! middle of. Such a session is left for a person ([`auto_resume_blocker`]).
//!
//! What a tool call row says about itself decides that, not how many rows
//! there are. A row is written the moment an agent announces a call, and the
//! Claude bridge announces one when the model's stream opens the tool-use
//! block, before the call has an input. A stream cut there is retried under
//! a new call id, and the first announcement stays behind, never run and
//! never answered. The failure that pauses a session on the network is the
//! same failure that cuts streams, so counting rows marked most network
//! pauses manual-only.

use std::collections::HashSet;

use super::{
    build_recovery_state_on, jitter_ms, log_recovery_state, metadata_for_state,
    stored_retry_schedule, PauseAccounting, RateLimitAutoRecovery, RateLimitScheduler,
};
use crate::store::{is_settled_tool_status, MessageRole, Session, SessionMessage, Store};

/// The bookkeeping `reason` of a session with no agent session to reload.
const MISSING_AGENT_SESSION_REASON: &str = "missing_agent_session_id";
/// The bookkeeping `reason` of a session whose turn stopped with a tool call
/// that may have been running.
pub(super) const PENDING_TOOL_CALL_REASON: &str = "pending_tool_call";

/// Why `session` must not be resumed by the scheduler, as the `reason` its
/// bookkeeping stores. `None` when it may be.
pub(super) fn auto_resume_blocker(
    store: &Store,
    session: &Session,
) -> Result<Option<&'static str>, String> {
    if session.agent_id.is_none() {
        return Ok(Some(MISSING_AGENT_SESSION_REASON));
    }

    let messages = store
        .get_session_messages(&session.id)
        .map_err(|e| e.to_string())?;
    Ok(turn_has_open_tool_call(last_turn(&messages)).then_some(PENDING_TOOL_CALL_REASON))
}

/// The rows after the last user message: the turn that was stopped.
///
/// Only that turn matters. A call left unanswered by some past turn (an app
/// quit, a crash, a cancel mid-call) never gets a result row, and holding it
/// against the session would downgrade every later pause of a long-lived
/// session to a manual resume over one messy turn in its history.
fn last_turn(messages: &[SessionMessage]) -> &[SessionMessage] {
    let start = messages
        .iter()
        .rposition(|message| message.role == MessageRole::User)
        .map_or(0, |user| user + 1);
    &messages[start..]
}

/// Whether a tool call of `turn` may have been running when the turn stopped.
///
/// A call row that carries its ACP call id is judged by itself: it is open
/// unless a result row answers that id or the row shows the call is over or
/// never ran ([`may_be_running`]).
///
/// Rows without a call id are ones stored before the id was written with the
/// row, and carry nothing to judge by. Those are counted, a call against a
/// result. The count is of outstanding calls and not a single flag, because
/// agents issue calls in parallel: call A, call B, result A leaves B open.
fn turn_has_open_tool_call(turn: &[SessionMessage]) -> bool {
    let answered: HashSet<&str> = turn
        .iter()
        .filter(|message| message.role == MessageRole::ToolResult)
        .filter_map(|message| message.acp.acp_tool_call_id.as_deref())
        .collect();

    let mut unidentified_outstanding: usize = 0;
    for message in turn {
        match (&message.role, message.acp.acp_tool_call_id.as_deref()) {
            (MessageRole::ToolCall, Some(call_id)) => {
                if !answered.contains(call_id) && may_be_running(message) {
                    return true;
                }
            }
            (MessageRole::ToolCall, None) => unidentified_outstanding += 1,
            (MessageRole::ToolResult, None) => {
                unidentified_outstanding = unidentified_outstanding.saturating_sub(1)
            }
            _ => {}
        }
    }
    unidentified_outstanding > 0
}

/// Whether an unanswered tool call row is of a call that may be running.
///
/// It is not when its status is terminal: a finished call does not always
/// get a result row (a `Read` of an image has no text to store).
///
/// It is not when it is still `pending` with no input: the call was
/// announced and its input never arrived, so it was never run. Every call
/// the Claude bridge runs has its input first, an empty object for a tool
/// that takes none. Goose announces a call with its input already in place
/// (`a_goose_tool_call_blocks_from_its_first_announcement`), so its calls
/// block from the first row.
///
/// Anything else may be running: `in_progress`, `pending` with an input, or
/// a row whose status has not been written yet.
fn may_be_running(call: &SessionMessage) -> bool {
    let status = call.acp.acp_tool_status.as_deref();
    if is_settled_tool_status(status) {
        return false;
    }
    let announced_only = status == Some("pending") && call.acp.acp_raw_input.is_none();
    !announced_only
}

impl RateLimitScheduler {
    /// Judge again a row stored as manual-only over an open tool call, and
    /// give it back to the scheduler if nothing blocks it now.
    ///
    /// A stored blocker is otherwise final, and a build that counted rows
    /// stored it for every session paused with a cut-off announcement in its
    /// turn. Those rows are still paused, and are released here.
    ///
    /// A released row gets the bookkeeping of a pause that happens now: a
    /// network pause waits for the gate, an API-limit pause takes its next
    /// counted attempt. The time it spent manual-only was not spent backing
    /// off, so the 24 hour window starts again.
    ///
    /// The verdict cannot change while the row stays paused, since nothing
    /// writes to its transcript, and reading a transcript is not cheap. So
    /// each row is judged once per launch, not on every tick. A row paused
    /// after this is judged by the pause path and never needs it.
    pub(super) fn recheck_stored_tool_call_block(
        &self,
        store: &Store,
        session: &Session,
        state: RateLimitAutoRecovery,
        now: i64,
    ) -> Result<RateLimitAutoRecovery, String> {
        let blocked_on_tool_call = state.unsafe_to_auto_resume
            && state.reason.as_deref() == Some(PENDING_TOOL_CALL_REASON);
        if !blocked_on_tool_call
            || self
                .rechecked_tool_call_blocks
                .lock()
                .unwrap()
                .contains(&session.id)
        {
            return Ok(state);
        }

        let blocker = auto_resume_blocker(store, session)?;
        self.rechecked_tool_call_blocks
            .lock()
            .unwrap()
            .insert(session.id.clone());
        if blocker.is_some() {
            return Ok(state);
        }

        let kind = session.rate_limit_kind.as_deref();
        let schedule = stored_retry_schedule(session, now);
        let waited = RateLimitAutoRecovery {
            first_limited_at: now,
            ..state
        };
        let released = build_recovery_state_on(
            Some(&waited),
            kind,
            PauseAccounting::Waiting,
            schedule,
            now,
            None,
            jitter_ms(schedule.jitter_bound_ms()),
        );
        store
            .merge_session_provider_metadata(&session.id, &metadata_for_state(&released))
            .map_err(|e| e.to_string())?;
        log::info!(
            "[rate_limit_recovery] session {} no longer has an open tool call; \
             releasing it from manual resume",
            session.id
        );
        log_recovery_state(session, kind, &released);
        Ok(released)
    }
}

#[cfg(test)]
mod tests;
