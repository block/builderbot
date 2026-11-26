//! Where the turn that was stopped starts in a session's transcript.
//!
//! Only that turn's tool calls are held against a paused session. A call
//! left unanswered by some past turn (an app quit, a crash, a cancel
//! mid-call) never gets a result row, and holding it against the session
//! would downgrade every later pause of a long-lived session to a manual
//! resume over one messy turn in its history.
//!
//! A user message usually starts a turn, but not always. A message steered
//! into a turn in flight is stored as a plain user row too
//! (`MessageWriter::record_user_message`), with nothing on the row to tell
//! it by, and the calls that were running when it arrived keep running.
//! Taking it for the start of the turn would leave those calls out.
//!
//! What tells the two apart is what the connection wrote around the row
//! (`Store::get_session_turn_boundary_messages`):
//!
//! - A run's prompt is written before its connection exists, so the next
//!   thing after it is that connection's `initialize`
//!   (`Store::get_turn_prompt_message` finds a run's prompt the same way).
//! - A `prompt_response` or `prompt_error` ends a turn, so the user message
//!   after one starts the next: a follow-up served by a connection that was
//!   holding or idle, or the prompt sent after an interrupt.
//! - Any other user message written after a connection's `initialize`
//!   arrived while a turn was in flight, and leaves the start where it was.
//!
//! Where the rows cannot say, the earlier start is kept, so the mistake is
//! a manual resume and not a resume over a running call. That covers a turn
//! whose end left no row: a `prompt_response` is stored only when the agent
//! reported usage with it.
//!
//! One case goes the other way. A connection that reattaches to a turn in
//! flight writes an `initialize` of its own, and a message steered in
//! before that turn's next output is then taken for a run's prompt.

use crate::store::{MessageRole, SessionMessage};

/// The rows of the turn that was stopped: `messages` (the visible
/// transcript) from the row after the user message that started it.
/// `boundaries` are the session's hidden turn-boundary rows.
///
/// A transcript with no `initialize` row was stored before connections
/// wrote one. Nothing in it can show a steered message, so every user
/// message in it starts a turn.
pub(super) fn stopped_turn<'a>(
    messages: &'a [SessionMessage],
    boundaries: &[SessionMessage],
) -> &'a [SessionMessage] {
    let mut turn = TurnStart::default();
    let mut boundaries = boundaries.iter().peekable();
    for (index, message) in messages.iter().enumerate() {
        while let Some(boundary) = boundaries.next_if(|boundary| boundary.id < message.id) {
            turn.see_boundary(boundary);
        }
        if message.role == MessageRole::User {
            turn.see_user_message(index);
        } else {
            turn.see_output();
        }
    }
    for boundary in boundaries {
        turn.see_boundary(boundary);
    }
    &messages[turn.start..]
}

/// The start of the turn in flight, as the transcript read so far shows it.
#[derive(Default)]
struct TurnStart {
    /// The index of the turn's first row: the one after its user message.
    start: usize,
    /// A connection has written its `initialize`. Before the first one
    /// there is nothing to tell a steered message by.
    connection_seen: bool,
    /// A turn is in flight: a user message now is steered into it.
    in_flight: bool,
    /// A user message that arrived with a turn in flight, and nothing
    /// visible after it yet. It is a new run's prompt if an `initialize`
    /// comes next, and a steered message otherwise.
    undecided: Option<usize>,
}

impl TurnStart {
    fn see_user_message(&mut self, index: usize) {
        if self.in_flight {
            self.undecided = Some(index);
        } else {
            self.start_turn_after(index);
        }
    }

    /// The agent's output: whatever user message came before it was read by
    /// a connection that already existed.
    fn see_output(&mut self) {
        self.undecided = None;
    }

    fn see_boundary(&mut self, boundary: &SessionMessage) {
        match boundary.acp.acp_event_kind.as_deref() {
            Some("initialize") => {
                self.connection_seen = true;
                self.in_flight = true;
                if let Some(index) = self.undecided.take() {
                    self.start_turn_after(index);
                }
            }
            Some("prompt_response" | "prompt_error") => {
                self.in_flight = false;
                self.undecided = None;
            }
            _ => {}
        }
    }

    fn start_turn_after(&mut self, index: usize) {
        self.start = index + 1;
        self.undecided = None;
        self.in_flight = self.connection_seen;
    }
}

#[cfg(test)]
mod tests;
