//! What a session's transcript last says of its agent's credential.
//!
//! An agent's sessions on one machine share a credential, and a session
//! whose turn the agent ended with `auth_required` asks the others whether
//! it works (`session_runner::auth_resume`). The transcript is the record:
//! the driver stores a row for a tool call, for the turn's prompt response
//! and for the prompt error the agent answered with, in the order they
//! happened.
//!
//! [`Store::credential_signs`] reads, for each session asked about, the
//! newest row that shows the credential was taken and what came after it.
//! Only what came after matters. A session whose provider answered and then
//! refused it is a session that was refused: the answer was to a request
//! made while the credential still worked, and may have been on its way
//! since before another session failed.

use rusqlite::{params, OptionalExtension, Statement};

use super::messages::CREDENTIAL_ANSWER_ROWS;
use super::{Store, StoreError};

/// A transcript row: its id, which orders the rows of every session by when
/// they were stored, and that time (`store::now_timestamp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowMark {
    pub id: i64,
    pub created_at: i64,
}

/// What a session's transcript holds after its agent refused a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinceRefusal {
    /// No message: the session has started no turn since.
    Nothing,
    /// The prompt asked about ([`Store::credential_signs`]'s `prompt`), in
    /// the row marked: when it was sent is what says whether a run that
    /// ended since was the one the prompt began.
    PromptSent(RowMark),
    /// Some other message to the agent.
    OtherMessage,
}

/// A prompt the agent answered with the error code asked about, after the
/// last row that showed its credential was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialRefusal {
    pub at: RowMark,
    /// Whether the prompt asked about was sent between the session's last
    /// answer and this refusal, so that the refusal is all the agent that
    /// took the prompt has had from its provider.
    pub of_prompt: bool,
    pub since: SinceRefusal,
}

/// [`Store::credential_signs`] for one session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CredentialSigns {
    /// The newest row only an answer from the agent's provider produces: a
    /// tool call, a result the agent did not mark as an error, or the
    /// prompt response of a turn that was not cancelled.
    pub answered: Option<RowMark>,
    /// The newest refusal after that, if there is one.
    pub refused: Option<CredentialRefusal>,
}

/// The newest answer row of session `?1`.
///
/// A tool's result is not one. It is recorded when the tool finishes on
/// this machine and says nothing about what the provider will make of the
/// request that carries it back: a session that was in the middle of a long
/// command when the credential stopped working records one before it finds
/// out. Nor is agent text, which is how an agent prints a refusal.
pub(super) fn newest_answer_sql() -> String {
    format!(
        "SELECT id, created_at FROM session_messages
         WHERE session_id = ?1 AND acp_origin IS NULL AND ({CREDENTIAL_ANSWER_ROWS})
         ORDER BY id DESC LIMIT 1"
    )
}

/// The newest prompt error of session `?1` with code `?3` among the rows
/// after `?2`.
pub(super) const NEWEST_REFUSAL_SQL: &str = "SELECT id, created_at FROM session_messages
     WHERE session_id = ?1 AND acp_event_kind = 'prompt_error' AND id > ?2
       AND CASE WHEN json_valid(acp_content)
                THEN json_extract(acp_content, '$.code') = ?3
                ELSE 0 END
     ORDER BY id DESC LIMIT 1";

/// The messages sent to the agent of session `?1` after row `?2`, oldest
/// first, with when each was stored and whether it is the prompt `?3`.
pub(super) const MESSAGES_SINCE_SQL: &str =
    "SELECT id, created_at, content = ?3 FROM session_messages
     WHERE session_id = ?1 AND id > ?2 AND role = 'user'
     ORDER BY id";

fn row_mark(row: &rusqlite::Row<'_>) -> rusqlite::Result<RowMark> {
    Ok(RowMark {
        id: row.get(0)?,
        created_at: row.get(1)?,
    })
}

struct Statements<'conn> {
    answer: Statement<'conn>,
    refusal: Statement<'conn>,
    messages: Statement<'conn>,
}

impl Statements<'_> {
    fn signs(
        &mut self,
        session_id: &str,
        refusal_code: i64,
        prompt: &str,
    ) -> Result<CredentialSigns, StoreError> {
        let answered = self
            .answer
            .query_row(params![session_id], row_mark)
            .optional()?;
        let after = answered.map_or(0, |answer| answer.id);
        let Some(at) = self
            .refusal
            .query_row(params![session_id, after, refusal_code], row_mark)
            .optional()?
        else {
            return Ok(CredentialSigns {
                answered,
                refused: None,
            });
        };
        let mut of_prompt = false;
        let mut since = SinceRefusal::Nothing;
        let mut rows = self.messages.query(params![session_id, after, prompt])?;
        while let Some(row) = rows.next()? {
            let sent = row_mark(row)?;
            let is_prompt: bool = row.get(2)?;
            if sent.id < at.id {
                of_prompt |= is_prompt;
            } else if is_prompt {
                since = SinceRefusal::PromptSent(sent);
            } else if since == SinceRefusal::Nothing {
                since = SinceRefusal::OtherMessage;
            }
        }
        Ok(CredentialSigns {
            answered,
            refused: Some(CredentialRefusal {
                at,
                of_prompt,
                since,
            }),
        })
    }
}

impl Store {
    /// What the transcript of each of `session_ids` last says of its
    /// agent's credential, in the order given: the newest row its provider's
    /// answer produced, and the newest prompt the agent answered with error
    /// `refusal_code` after that, with whether `prompt` was sent between the
    /// two and what was sent since.
    ///
    /// One reader for the whole list, and none for an empty one. Each
    /// session's rows are read from the newest back to its last answer and
    /// no further, so the read is short for a session that has just been
    /// working, which is every session a caller has reason to ask about.
    pub fn credential_signs(
        &self,
        session_ids: &[String],
        refusal_code: i64,
        prompt: &str,
    ) -> Result<Vec<CredentialSigns>, StoreError> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.read_conn();
        let mut statements = Statements {
            answer: conn.prepare(&newest_answer_sql())?,
            refusal: conn.prepare(NEWEST_REFUSAL_SQL)?,
            messages: conn.prepare(MESSAGES_SINCE_SQL)?,
        };
        session_ids
            .iter()
            .map(|session_id| statements.signs(session_id, refusal_code, prompt))
            .collect()
    }
}
