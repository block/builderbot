//! The note a woken session owes, and the follow-up that asks for it.
//!
//! A project session that ends its turn to wait publishes a note first that
//! says the work is still going. The turn Staged starts with the wake-up is
//! the one that was to replace it, and nobody is watching that turn. If it
//! ends without a `write_note` call, the stored note has a body, and the
//! post-completion hooks would keep "still running, results to follow" as
//! the session's result. So that turn owes its note a revision, and gets the
//! one automatic follow-up even with a body stored
//! (`super::note_write_followup_due`).
//!
//! The obligation is the turn's, not the run's. A woken turn can be cut
//! short and carried on by another run: a rate limit or a network failure
//! pauses it and the scheduler resumes it, Staged quits and launch resume
//! continues it, or it is stopped and the user presses Resume. The run that
//! carries it on starts on a resume prompt, not on the wake-up message, and
//! owes the same revision. [`run_owes_woken_note`] reads that from the
//! transcript, which is the one record of what a turn was started with.

use crate::launch_resume::plan::{
    PROJECT_SESSION_RESUME_PROMPT, PROJECT_SESSION_WAITING_RESUME_PROMPT,
    REPO_SESSION_RESUME_PROMPT,
};
use crate::rate_limit_scheduler::{AUTO_RETRY_RESUME_PROMPT, NETWORK_RESUME_PROMPT};
use crate::session_wakeups::message::is_wake_up_message;
use crate::store::{MessageRole, Store};

use super::auth_resume::AUTH_RESUME_PROMPT;
use super::{
    note_write_followup_due, note_write_followup_prompt, stored_note_has_body,
    woken_note_followup_prompt,
};

/// Whether `prompt` is one Staged sends to carry an interrupted turn on: the
/// automatic resume after a rate-limit or network pause (which is also what
/// every Resume button sends), the resume of a session that was running
/// when Staged was closed, or the resume of a turn the agent ended with a
/// transient `auth_required` (`auth_resume`; sent inside the run, so no run
/// starts on it, but a later run finds it in the transcript). The app keeps
/// the same list (`stagedResumePrompts.ts`).
///
/// Such a prompt asks for nothing new. The turn it starts is the turn that
/// was cut short, and owes what that one owed.
pub(super) fn is_resume_prompt(prompt: &str) -> bool {
    [
        AUTO_RETRY_RESUME_PROMPT,
        NETWORK_RESUME_PROMPT,
        REPO_SESSION_RESUME_PROMPT,
        PROJECT_SESSION_RESUME_PROMPT,
        PROJECT_SESSION_WAITING_RESUME_PROMPT,
        AUTH_RESUME_PROMPT,
    ]
    .contains(&prompt.trim())
}

/// Whether the run starting on `prompt` owes the session's note a revision:
/// it delivers a wake-up, or it carries on a turn that did and has not
/// published since.
///
/// The second case is read from the transcript. Going back from the newest
/// user message past every resume prompt (this run's own, if it is stored
/// already, and those of earlier attempts to carry the turn on), the first
/// message that is not one is what the interrupted turn was started with.
/// When that is a wake-up message and the session's note has not changed
/// since it arrived, the revision is still owed.
///
/// Anything else between the wake-up and the resume ends the obligation: a
/// message from the user (the turn is theirs now, and its reply is a chat
/// answer like any other), and Staged's own follow-up or diagram correction
/// (the woken turn was asked once already, which is all a turn is asked).
///
/// A failed read counts as not owed: the follow-up costs an agent turn, and
/// is not spent on a guess.
pub(super) fn run_owes_woken_note(store: &Store, session_id: &str, prompt: &str) -> bool {
    if is_wake_up_message(prompt) {
        return true;
    }
    if !is_resume_prompt(prompt) {
        return false;
    }
    let messages = match store.get_session_messages(session_id) {
        Ok(messages) => messages,
        Err(e) => {
            log::warn!(
                "Session {session_id}: could not read the transcript to see whether the turn \
                 being resumed was started by a wake-up: {e}"
            );
            return false;
        }
    };
    let Some(started_with) = messages
        .iter()
        .rev()
        .filter(|message| message.role == MessageRole::User)
        .find(|message| !is_resume_prompt(&message.content))
    else {
        return false;
    };
    is_wake_up_message(&started_with.content)
        && !note_written_at(store, session_id).is_some_and(|at| at > started_with.created_at)
}

/// When (ms) the note the session writes last changed; `None` when it has
/// none.
fn note_written_at(store: &Store, session_id: &str) -> Option<i64> {
    let repo = store
        .get_note_by_session(session_id)
        .ok()
        .flatten()
        .map(|note| note.updated_at);
    let project = store
        .get_project_note_by_session(session_id)
        .ok()
        .flatten()
        .map(|note| note.updated_at);
    repo.or(project)
}

/// The automatic follow-up a note session's completed turn gets, when one is
/// due (`super::note_write_followup_due`): the prompt to send, or `None`.
///
/// `woken_run` is [`run_owes_woken_note`] for the run. A follow-up that is
/// due with a body already stored is due because of it, so that turn is told
/// what happened to its note (`super::woken_note_followup_prompt`); every
/// other one is asked to write the note.
pub(super) fn turn_followup(
    store: &Store,
    session_id: &str,
    turn_delivered: bool,
    woken_run: bool,
    attempts_used: u32,
    note_draft_path: Option<&str>,
) -> Option<String> {
    let note_has_body = stored_note_has_body(store, session_id);
    note_write_followup_due(
        turn_delivered,
        note_has_body,
        crate::session_wakeups::is_armed(store, session_id),
        woken_run,
        attempts_used,
    )
    .then(|| {
        if note_has_body {
            woken_note_followup_prompt(note_draft_path)
        } else {
            note_write_followup_prompt(note_draft_path)
        }
    })
}
