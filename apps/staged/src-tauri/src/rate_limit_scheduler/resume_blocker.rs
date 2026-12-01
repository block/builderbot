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
//!
//! Only the calls of the turn that was stopped are judged; `stopped_turn`
//! finds where it starts.

use std::collections::HashSet;

use super::{
    build_recovery_state_on, jitter_ms, log_recovery_state, metadata_for_state,
    stored_retry_schedule, PauseAccounting, RateLimitAutoRecovery, RateLimitScheduler,
};
use crate::store::{is_settled_tool_status, MessageRole, Session, SessionMessage, Store};

mod stopped_turn;

use stopped_turn::stopped_turn;

/// The bookkeeping `reason` of a session with no agent session to reload.
pub(super) const MISSING_AGENT_SESSION_REASON: &str = "missing_agent_session_id";
/// The bookkeeping `reason` of a session whose turn stopped with a tool call
/// that may have been running.
pub(super) const PENDING_TOOL_CALL_REASON: &str = "pending_tool_call";

/// The provider whose bridge announces a tool call before the call has its
/// input, and gives every call it runs an input first (see
/// [`may_be_running`]).
const CLAUDE_PROVIDER: &str = "claude";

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
    let boundaries = store
        .get_session_turn_boundary_messages(&session.id)
        .map_err(|e| e.to_string())?;
    let announcements = if session.provider.as_deref() == Some(CLAUDE_PROVIDER) {
        Announcements::BeforeInput
    } else {
        Announcements::Unknown
    };
    let turn = stopped_turn(&messages, &boundaries);
    Ok(turn_has_open_tool_call(turn, announcements).then_some(PENDING_TOOL_CALL_REASON))
}

/// What is known of how a session's agent announces a tool call, which
/// decides how a call row that is `pending` with no input is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Announcements {
    /// The agent announces a call before the call has its input, and never
    /// runs one without an input. A row with none was never run.
    BeforeInput,
    /// Nothing is established. A row with no input may be of a running call.
    Unknown,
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
fn turn_has_open_tool_call(turn: &[SessionMessage], announcements: Announcements) -> bool {
    let answered: HashSet<&str> = turn
        .iter()
        .filter(|message| message.role == MessageRole::ToolResult)
        .filter_map(|message| message.acp.acp_tool_call_id.as_deref())
        .collect();

    let mut unidentified_outstanding: usize = 0;
    for message in turn {
        match (&message.role, message.acp.acp_tool_call_id.as_deref()) {
            (MessageRole::ToolCall, Some(call_id)) => {
                if !answered.contains(call_id) && may_be_running(message, announcements) {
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
/// It is not when it is still `pending` with no input and the agent is one
/// that announces calls before their input ([`Announcements::BeforeInput`]):
/// the call was announced and its input never arrived, so it was never run.
/// That holds for the Claude bridge, where every call that runs has its
/// input first, an empty object for a tool that takes none. It is not
/// established for any other agent, and a missing input does not show it:
/// stored Codex rows finish `completed` with no input ever recorded. So for
/// every other agent, and for a row whose session names no provider, a
/// `pending` row with no input may be of a running call.
///
/// Goose announces a call with its input already in place
/// (`a_goose_tool_call_blocks_from_its_first_announcement`), and leaves the
/// input out only for a tool request with no arguments object. Either row
/// blocks.
///
/// Anything else may be running: `in_progress`, `pending` with an input, or
/// a row whose status has not been written yet.
fn may_be_running(call: &SessionMessage, announcements: Announcements) -> bool {
    let status = call.acp.acp_tool_status.as_deref();
    if is_settled_tool_status(status) {
        return false;
    }
    let announced_only = announcements == Announcements::BeforeInput
        && status == Some("pending")
        && call.acp.acp_raw_input.is_none();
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
    /// counted attempt. That attempt is the blocked pause's own: a blocked
    /// pause leaves `attempt` as it found it, so counting it now stores what
    /// that pause would have, had it been judged as it is here. A row
    /// blocked at the attempt cap therefore gives up, as that pause would
    /// have. The time it spent manual-only was not spent backing off, so the
    /// 24 hour window starts again.
    ///
    /// The verdict cannot change while the row stays paused, since nothing
    /// writes to its transcript, and reading a transcript is not cheap. So
    /// each row is judged once per launch, not on every tick. A row paused
    /// after this is judged by the pause path and never needs it.
    ///
    /// A row counts as judged once its verdict has taken effect: it stays
    /// blocked, or its release is stored. A transcript that could not be
    /// read or a release that could not be written leaves it to be judged
    /// again on the next tick.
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

        if auto_resume_blocker(store, session)?.is_some() {
            self.mark_tool_call_block_rechecked(&session.id);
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
        self.mark_tool_call_block_rechecked(&session.id);
        log::info!(
            "[rate_limit_recovery] session {} no longer has an open tool call; \
             releasing it from manual resume",
            session.id
        );
        log_recovery_state(session, kind, &released);
        Ok(released)
    }

    fn mark_tool_call_block_rechecked(&self, session_id: &str) {
        self.rechecked_tool_call_blocks
            .lock()
            .unwrap()
            .insert(session_id.to_string());
    }
}

#[cfg(test)]
mod tests;
