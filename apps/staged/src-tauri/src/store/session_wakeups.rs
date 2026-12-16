//! Armed wake-ups: a session's request to be started again when other
//! sessions end (migration 0055).
//!
//! A row exists only while the request is armed. The wake-up service
//! (`crate::session_wakeups`) owns the meaning: what counts as ended, when
//! the condition holds, and how the wake-up is delivered. This module stores
//! the rows and gives the service two reads it cannot assemble safely from
//! separate calls:
//!
//! - [`Store::arm_session_wakeup_unless`] evaluates the condition and arms
//!   the row in one transaction, so a target that ends while the request is
//!   being registered is either seen by the evaluation or lands after the
//!   row exists and is seen by the next one.
//! - [`Store::session_wakeup_snapshot`] reads a row, its session, its
//!   targets and its follow-up queue under one read snapshot, so the service
//!   decides on a state that existed at one moment.
//! - [`Store::transition_to_running_for_wakeup`] reads that snapshot again
//!   and claims the session in one transaction, so the service's decision is
//!   asked for once more on the rows the claim is made on, and nothing lands
//!   between that answer and the claim. The claim leaves the row armed: a
//!   wake-up is never lost to a claim whose resume does not start.
//!
//! A session's wake-up also decides whether the end of its turn is a finish
//! (`sessions.finished_at`, migration 0060): a turn that ends `completed`
//! with a row here is the session waiting. So how a row goes away matters to
//! that column, and the three ways are kept apart:
//!
//! - **Delivered** ([`Store::spend_session_wakeup_armed_at`]): the delivery
//!   removes it once the resume it claimed the session for has been
//!   launched. The turn the session was woken for can end before that
//!   removal runs, and is then read as one that ends waiting, so the removal
//!   records the finish of a session it finds `completed`. A session it
//!   finds ended by an app quit keeps the row instead.
//! - **Given up on** ([`Store::give_up_session_wakeup_armed_at`]): the
//!   service removes it with no turn to follow, and the session's last turn
//!   becomes its finish.
//! - **Called off** ([`Store::delete_session_wakeup`],
//!   [`Store::delete_session_wakeup_armed_at`]): the user stopped the wait or
//!   the run, or the session cleared it mid-turn. Nothing is recorded.
//!
//! Arming, replacing and clearing a row raise the store's session status
//! signal (see [`super::session_signal`]): they change what the service has
//! to do exactly as a status write does.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, PoisonError};

use rusqlite::{params, params_from_iter, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::deferred_log::store_log;
use super::id_lists::{distinct, placeholders, IDS_PER_STATEMENT};
use super::models::{CompletionReason, QueuedSessionMessageStatus, Session, SessionStatus};
use super::sessions::RESUME_CLAIM_UPDATE;
use super::{now_timestamp, Store, StoreError};

/// Which of its targets a wake-up waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeupMode {
    /// Every target has ended.
    All,
    /// At least one target has ended.
    Any,
}

impl WakeupMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Any => "any",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "all" => Some(Self::All),
            "any" => Some(Self::Any),
            _ => None,
        }
    }
}

/// The artifact a target session produces, as its repo-session handle names
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeupArtifactKind {
    Note,
    Commit,
    Review,
}

impl WakeupArtifactKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Commit => "commit",
            Self::Review => "review",
        }
    }
}

/// One session a wake-up waits on: the decoded form of the handle
/// `start_repo_session` returned for it, kept whole so the wake-up message
/// can hand the same handle back and name the artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeupTarget {
    pub session_id: String,
    pub artifact_kind: WakeupArtifactKind,
    pub artifact_id: String,
}

/// An armed wake-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionWakeup {
    /// The session that is waiting, and will be resumed.
    pub session_id: String,
    pub mode: WakeupMode,
    pub targets: Vec<WakeupTarget>,
    /// When (ms) to wake the session with the targets' current state even if
    /// the condition has not been met. `None` for no check-in.
    pub check_in_at: Option<i64>,
    /// When (ms) the wake-up was armed. With `session_id` it identifies this
    /// arming: a replacement is armed later.
    pub created_at: i64,
}

/// What [`Store::arm_session_wakeup_unless`] did.
#[derive(Debug, Clone)]
pub struct WakeupArming {
    /// Whether the wake-up is now armed. `false` when the condition already
    /// held: nothing is armed, and an earlier wake-up for the session is
    /// gone.
    pub armed: bool,
    /// The target sessions as the transaction read them, in the order of the
    /// wake-up's targets; `None` for one that no longer exists. What the
    /// decision was made on, so the caller reports the same state.
    pub targets: Vec<Option<Session>>,
}

/// An armed wake-up with everything its evaluation reads, from one read
/// snapshot.
#[derive(Debug, Clone)]
pub struct WakeupSnapshot {
    pub wakeup: SessionWakeup,
    /// The waiting session. `None` only if it was deleted with foreign keys
    /// unenforced, which the store never runs with.
    pub session: Option<Session>,
    /// The target sessions, in the order of the wake-up's targets; `None`
    /// for one that no longer exists.
    pub targets: Vec<Option<Session>>,
    /// Whether the waiting session has a follow-up message that has not been
    /// sent yet (queued, or claimed and on its way).
    pub has_queued_message: bool,
    /// When (ms) the follow-up that is on its way was claimed for sending:
    /// the latest claim among the session's `sending` messages. `None` when
    /// none is being sent.
    pub message_claimed_at: Option<i64>,
}

const WAKEUP_COLUMNS: &str = "session_id, mode, targets, check_in_at, created_at";

impl Store {
    /// Arm `wakeup`, replacing the session's earlier one, unless `satisfied`
    /// says its condition already holds.
    ///
    /// The target rows are read and the wake-up written in one transaction on
    /// the write connection, which every status writer of this process also
    /// takes, and the transaction takes the database's write lock at its
    /// start, which keeps another Staged process out. So no target can change
    /// status between the read `satisfied` judges and the write: a target
    /// that ends during the call either ended before the read, and is seen
    /// by it, or ends after the row is armed, and is seen by the service's
    /// next evaluation.
    ///
    /// `satisfied` gets the target sessions in the order of
    /// `wakeup.targets`. It runs with the write connection held, so it must
    /// not call the store. `Ok(true)` arms nothing and removes the session's
    /// earlier wake-up, since the caller asked to replace it and has its
    /// answer; `Ok(false)` arms the row; `Err` leaves everything as it was.
    ///
    /// A wake-up with no targets is refused: clearing is
    /// [`Self::delete_session_wakeup`].
    pub fn arm_session_wakeup_unless(
        &self,
        wakeup: &SessionWakeup,
        satisfied: impl FnOnce(&[Option<Session>]) -> Result<bool, StoreError>,
    ) -> Result<WakeupArming, StoreError> {
        if wakeup.targets.is_empty() {
            return Err(StoreError(
                "A wake-up needs at least one session to wait on".to_string(),
            ));
        }
        let targets_json = serde_json::to_string(&wakeup.targets)
            .map_err(|e| StoreError(format!("Failed to serialize wake-up targets: {e}")))?;

        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let waiting_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
            params![wakeup.session_id],
            |row| row.get(0),
        )?;
        if !waiting_exists {
            return Err(StoreError(format!(
                "Session not found: {}",
                wakeup.session_id
            )));
        }
        let targets = read_targets(&tx, &wakeup.targets)?;
        let armed = !satisfied(&targets)?;
        if armed {
            tx.execute(
                "INSERT INTO session_wakeups (session_id, mode, targets, check_in_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(session_id) DO UPDATE SET
                     mode = excluded.mode,
                     targets = excluded.targets,
                     check_in_at = excluded.check_in_at,
                     created_at = excluded.created_at",
                params![
                    wakeup.session_id,
                    wakeup.mode.as_str(),
                    targets_json,
                    wakeup.check_in_at,
                    wakeup.created_at,
                ],
            )?;
        } else {
            tx.execute(
                "DELETE FROM session_wakeups WHERE session_id = ?1",
                params![wakeup.session_id],
            )?;
        }
        tx.commit()?;
        // Whatever row the session had is gone or rewritten: one that
        // cannot be decoded after this is another row, and is reported.
        REPORTED_UNDECODABLE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&wakeup.session_id);
        self.status_signal.raise();
        Ok(WakeupArming { armed, targets })
    }

    /// The session's armed wake-up, if it has one.
    pub fn get_session_wakeup(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionWakeup>, StoreError> {
        let conn = self.read_conn();
        get_wakeup(&conn, session_id)
    }

    /// The armed wake-ups among `session_ids`, keyed by session, all from
    /// one reader and one snapshot. A session with none armed has no entry.
    ///
    /// For a client catching up on many sessions at once (a project's notes
    /// list, a reconnected socket): one read per session was one reader
    /// checkout per row for an answer that is nearly always "none".
    ///
    /// An id given twice is read once.
    ///
    /// A row that cannot be decoded (a column holding a value of another
    /// type) is left out, and logged the first time this process meets it
    /// ([`decodable`]), and the rest are returned. Read one at
    /// a time, such a row failed its own session's request and no other;
    /// failing the statement here would take the answer away from every
    /// session asked about with it, on every request the list makes.
    ///
    /// To a client a row left out is a session with no entry, and the
    /// client's store reads a session with no entry as one with no wake-up
    /// armed. So the session shows as not waiting wherever this client shows
    /// it: no badge on its row in a notes list, and no waiting notice or
    /// "Stop waiting" in its chat pane, which asks through the same request.
    /// Nothing tells the client that the answer was incomplete; the one log
    /// line is the only trace. That matches what happens to the session: a
    /// pass leaves the same row out ([`Self::list_session_wakeups`]), so it
    /// is not going to be woken. Only a client that still asks about one
    /// session at a time (a web shell cached from an older build) gets the
    /// row's error, from [`Self::get_session_wakeup`].
    pub fn get_session_wakeups(
        &self,
        session_ids: &[String],
    ) -> Result<HashMap<String, SessionWakeup>, StoreError> {
        let sessions = distinct(session_ids);
        let mut armed = HashMap::new();
        if sessions.is_empty() {
            return Ok(armed);
        }
        let conn = self.read_conn();
        for sessions in sessions.chunks(IDS_PER_STATEMENT) {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WAKEUP_COLUMNS} FROM session_wakeups WHERE session_id IN ({})",
                placeholders(sessions.len())
            ))?;
            let mut rows = stmt.query(params_from_iter(sessions.iter()))?;
            let asked = format!("a read of {} session(s)", sessions.len());
            for wakeup in decodable(&mut rows, &asked)? {
                armed.insert(wakeup.session_id.clone(), wakeup);
            }
        }
        Ok(armed)
    }

    /// Every armed wake-up, oldest first.
    ///
    /// A row that cannot be decoded is left out, as
    /// [`Self::get_session_wakeups`] leaves it out, and the rest are
    /// returned. This is the list a pass of the wake-up service works from:
    /// failing it on one such row ended every pass at "could not list
    /// wake-ups", so no session was woken at all for as long as the row was
    /// there. Left out, that row's session is the only one not woken. The
    /// row stays, and every list leaves it out, until its session arms
    /// another wake-up, which replaces every column of it. It is logged
    /// once ([`decodable`]), not by every list.
    pub fn list_session_wakeups(&self) -> Result<Vec<SessionWakeup>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {WAKEUP_COLUMNS} FROM session_wakeups ORDER BY created_at ASC, session_id ASC"
        ))?;
        let mut rows = stmt.query([])?;
        decodable(&mut rows, "the list of armed wake-ups")
    }

    /// The session's armed wake-up with its session, its targets and whether
    /// a follow-up is queued for it, all as of one moment. `None` when the
    /// session has no armed wake-up.
    pub fn session_wakeup_snapshot(
        &self,
        session_id: &str,
    ) -> Result<Option<WakeupSnapshot>, StoreError> {
        let conn = self.read_conn();
        read_snapshot(&conn, session_id)
    }

    /// Move the session's check-in to `not_before` (ms) if it is due sooner.
    /// Returns whether it was moved. A wake-up with no check-in keeps none,
    /// and one that is due later is left alone, so this never brings a
    /// check-in forward.
    pub fn defer_session_wakeup_check_in(
        &self,
        session_id: &str,
        not_before: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE session_wakeups SET check_in_at = ?2
             WHERE session_id = ?1 AND check_in_at < ?2",
            params![session_id, not_before],
        )?;
        Ok(rows > 0)
    }

    /// Claim the session for the resume that delivers its wake-up: the
    /// `running` write of [`Self::transition_to_running_clearing_agent_id`],
    /// made only if the wake-up armed at `armed_at` is still there, the row
    /// is still `completed`, and `still_due` says of the wake-up's snapshot
    /// as it is now that it is still to be delivered. Returns whether the
    /// row was claimed.
    ///
    /// The claim does not remove the wake-up. It stays armed until the
    /// delivery removes it, after the resume has been launched
    /// ([`Self::spend_session_wakeup_armed_at`]), so a claim whose resume
    /// never starts, because the app quit or this process died in between,
    /// leaves a wake-up that is delivered after the session's next turn.
    /// See `session_wakeups::deliver`.
    ///
    /// A delivery decides from a snapshot and claims afterwards, with other
    /// work in between that can wait a long time on a loaded machine. The
    /// plain claim takes any row that is not running, so what happened in
    /// between would be lost on it:
    ///
    /// - a run that ended `cancelled` or `error` since would be woken
    ///   although its wake-up is to be removed, and a "Stop waiting" that
    ///   removed the wake-up would be answered with the turn it was meant to
    ///   prevent. Both are conditions of the statement that claims.
    /// - whatever else the decision read may have moved: a message the user
    ///   sent the session since, which is to go first, a check-in that was
    ///   moved on, a target that is running again. Those are `still_due`'s
    ///   to judge, since what they mean for a wake-up is the service's rule
    ///   and not the store's.
    ///
    /// The snapshot is read and the row claimed in one transaction on the
    /// write connection, which takes the database's write lock at its start,
    /// as [`Self::arm_session_wakeup_unless`] does. So nothing this process
    /// or another writes can land between the read `still_due` judges and
    /// the claim: a message queued for the session, say, was either there
    /// to be read, or is queued for a session that is already `running`.
    ///
    /// `still_due` runs with the write connection held, so it must not call
    /// the store. It is not asked when the wake-up is gone or is another
    /// arming.
    pub fn transition_to_running_for_wakeup(
        &self,
        id: &str,
        agent_id_to_clear: Option<&str>,
        armed_at: i64,
        still_due: impl FnOnce(&WakeupSnapshot) -> bool,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let due = match read_snapshot(&tx, id)? {
            Some(snapshot) if snapshot.wakeup.created_at == armed_at => still_due(&snapshot),
            _ => false,
        };
        if !due {
            return Ok(false);
        }
        let rows = tx.execute(
            &format!(
                "{RESUME_CLAIM_UPDATE}
                 WHERE id = ?4 AND status = 'completed'
                   AND EXISTS (
                       SELECT 1 FROM session_wakeups
                       WHERE session_id = ?4 AND created_at = ?5
                   )"
            ),
            params![
                now_timestamp(),
                std::process::id(),
                agent_id_to_clear,
                id,
                armed_at
            ],
        )?;
        tx.commit()?;
        Ok(self.mark_session_status_written(id, rows))
    }

    /// Remove the session's armed wake-up, whichever arming it is. Returns
    /// whether there was one.
    ///
    /// The wait is called off: by the user ("Stop waiting"), or by the
    /// session itself asking mid-turn to wait on nothing. The turn that
    /// armed it is not recorded as the session's finish.
    pub fn delete_session_wakeup(&self, session_id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "DELETE FROM session_wakeups WHERE session_id = ?1",
            params![session_id],
        )?;
        if rows > 0 {
            self.status_signal.raise();
        }
        Ok(rows > 0)
    }

    /// Remove the session's armed wake-up if it is still the arming the
    /// caller read, the one armed at `created_at`. Returns whether it was
    /// removed.
    ///
    /// The service's delete of a wake-up it read, when the removal is not to
    /// count as the session finishing: the user stopped the run that has just
    /// ended. A session that was woken by another Staged process in the
    /// meantime and has armed a new wake-up keeps that one.
    pub fn delete_session_wakeup_armed_at(
        &self,
        session_id: &str,
        created_at: i64,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "DELETE FROM session_wakeups WHERE session_id = ?1 AND created_at = ?2",
            params![session_id, created_at],
        )?;
        if rows > 0 {
            self.status_signal.raise();
        }
        Ok(rows > 0)
    }

    /// The delivery's removal of the wake-up it acted on, the one armed at
    /// `created_at`, made once the resume it claimed the session for has
    /// been launched or has failed.
    ///
    /// The row is armed from the claim until this runs, which is what has a
    /// wake-up delivered again when its resume never started. It also means
    /// that the woken turn runs with the wake-up that started it still
    /// armed, and this removal is background store work that can wait a long
    /// time on a loaded machine. A turn that ends `completed` in that time is
    /// read by the trigger that stamps `sessions.finished_at` (migration
    /// 0060) as a turn that ends waiting, and no status write follows to
    /// correct it. So this removal records the finish: if the arming was
    /// removed and the session is `completed`, `finished_at` is set to the
    /// row's `updated_at` in the same transaction. That is the time of the
    /// write that ended the turn, as the trigger would have stamped it, or
    /// later if something has rewritten the row since (a title, say).
    ///
    /// What it finds, and does:
    ///
    /// - The woken turn is still running: the arming is removed and nothing
    ///   is recorded. The trigger stamps the turn's end, with the row gone.
    /// - The turn has ended `completed`: the trigger passed it over, and it
    ///   is stamped here.
    /// - The turn armed a new wake-up: that is another arming, so nothing is
    ///   removed and nothing recorded. The session is waiting again.
    /// - The turn, or the resume itself, failed: the arming is removed. The
    ///   trigger stamped the failure, wake-up or not, and only a `completed`
    ///   session is stamped here.
    /// - The user stopped the turn: the runner removed the wake-up when the
    ///   run ended (`session_wakeups::run_ended`), so there is nothing to
    ///   remove and nothing is recorded. A stop is not a finish.
    /// - An app quit ended the session (`cancelled` or `error` with reason
    ///   `app_quit`): the arming is left armed. The quit may have landed
    ///   before the turn began, in which case the wake-up's message was
    ///   never sent, and a wake-up waits through a quit in any case
    ///   (`session_wakeups::evaluate::waiting_session_state`): it is
    ///   delivered after the session's next turn.
    ///
    /// And if it never runs, because the process died first, the row is
    /// still armed and the wake-up is delivered again.
    pub fn spend_session_wakeup_armed_at(
        &self,
        session_id: &str,
        created_at: i64,
    ) -> Result<SpentWakeup, StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // The session's row, if this arming is still armed for it.
        let session: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT s.status, s.completion_reason
                 FROM session_wakeups w JOIN sessions s ON s.id = w.session_id
                 WHERE w.session_id = ?1 AND w.created_at = ?2",
                params![session_id, created_at],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((status, reason)) = session else {
            return Ok(SpentWakeup::NotArmed);
        };
        let quit_ended = reason.as_deref() == Some(CompletionReason::AppQuit.as_str())
            && (status == SessionStatus::Cancelled.as_str()
                || status == SessionStatus::Error.as_str());
        if quit_ended {
            return Ok(SpentWakeup::LeftForQuit);
        }
        tx.execute(
            "DELETE FROM session_wakeups WHERE session_id = ?1 AND created_at = ?2",
            params![session_id, created_at],
        )?;
        if status == SessionStatus::Completed.as_str() {
            tx.execute(
                "UPDATE sessions SET finished_at = updated_at WHERE id = ?1",
                params![session_id],
            )?;
        }
        tx.commit()?;
        self.status_signal.raise();
        Ok(SpentWakeup::Removed)
    }

    /// [`Self::delete_session_wakeup_armed_at`] for a wake-up the service
    /// gives up on: it removes the arming with no turn to follow, because
    /// the session cannot be resumed or the row names nothing to wait on.
    /// Returns whether it was removed.
    ///
    /// The turn that armed it was then the session's last, and nothing else
    /// will say so: the trigger that stamps `sessions.finished_at`
    /// (migration 0060) runs on a status write, and none is coming. So a
    /// session this leaves `completed` is given the time of the removal as
    /// its finish, in the same transaction. That is when it stopped waiting,
    /// which is when it became finished; the row keeps no record of when the
    /// turn itself ended.
    ///
    /// Only a `completed` session is stamped. One that failed was stamped by
    /// the trigger when it did, one that is running will be when its turn
    /// ends with no wake-up armed, and a stopped one is not finished. The
    /// session has no other wake-up to be waiting on: `session_id` is the
    /// table's primary key.
    pub fn give_up_session_wakeup_armed_at(
        &self,
        session_id: &str,
        created_at: i64,
    ) -> Result<bool, StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "DELETE FROM session_wakeups WHERE session_id = ?1 AND created_at = ?2",
            params![session_id, created_at],
        )?;
        if rows > 0 {
            tx.execute(
                "UPDATE sessions SET finished_at = ?2 WHERE id = ?1 AND status = 'completed'",
                params![session_id, now_timestamp()],
            )?;
        }
        tx.commit()?;
        if rows > 0 {
            self.status_signal.raise();
        }
        Ok(rows > 0)
    }
}

/// What [`Store::spend_session_wakeup_armed_at`] did with the wake-up a
/// delivery acted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpentWakeup {
    /// The arming was removed. If the session was `completed`, the end of
    /// its turn was recorded as its finish.
    Removed,
    /// There was nothing to remove: the arming went some other way (the run
    /// was stopped, the wait was called off, the session was deleted), or
    /// the session has armed another since, which is kept.
    NotArmed,
    /// The arming was left armed, because an app quit ended the session.
    LeftForQuit,
}

fn get_wakeup(conn: &Connection, session_id: &str) -> Result<Option<SessionWakeup>, StoreError> {
    conn.query_row(
        &format!("SELECT {WAKEUP_COLUMNS} FROM session_wakeups WHERE session_id = ?1"),
        params![session_id],
        row_to_wakeup,
    )
    .optional()
    .map_err(Into::into)
}

/// [`Store::session_wakeup_snapshot`] on `conn`: under one read snapshot
/// when `conn` is a reader, inside the caller's transaction when it is the
/// write connection.
fn read_snapshot(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<WakeupSnapshot>, StoreError> {
    let Some(wakeup) = get_wakeup(conn, session_id)? else {
        return Ok(None);
    };
    let session = Store::get_session_with_conn(conn, session_id)?;
    let targets = read_targets(conn, &wakeup.targets)?;
    let unsent = Store::list_queued_session_messages_with_conn(conn, session_id)?;
    let message_claimed_at = unsent
        .iter()
        .filter(|message| message.status == QueuedSessionMessageStatus::Sending)
        .filter_map(|message| message.claimed_at)
        .max();
    Ok(Some(WakeupSnapshot {
        wakeup,
        session,
        targets,
        has_queued_message: !unsent.is_empty(),
        message_claimed_at,
    }))
}

/// The sessions whose wake-up row this process has reported as one it
/// cannot decode ([`decodable`]). A session leaves when it arms again
/// ([`Store::arm_session_wakeup_unless`]), which replaces the row.
///
/// Kept for the process, not per store or per read: the row is met by
/// every pass of the wake-up service (one each 30 s, and one per session
/// status signal) and by every request a list makes that names its
/// session, and it stays until its session arms again. Nothing in the app
/// can remove it sooner, since the session shows as not waiting. Logged
/// each time, one row wrote some 2,880 lines a day.
static REPORTED_UNDECODABLE: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Whether this process is finding out for the first time that the wake-up
/// row of `session_id` cannot be decoded.
fn first_met_undecodable(session_id: &str) -> bool {
    REPORTED_UNDECODABLE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(session_id.to_string())
}

/// The wake-ups of `rows` that can be decoded, in the order read. One that
/// cannot (a column holding a value of another type) is left out and the
/// rest are returned. An error stepping the statement still fails the read.
///
/// Such a row is logged once per process: by the first read to meet it,
/// naming its session and `asked`, the read it is being left out of. Every
/// later read leaves it out without a line. Rows whose session id cannot
/// be read either share one line between them.
fn decodable(rows: &mut rusqlite::Rows<'_>, asked: &str) -> Result<Vec<SessionWakeup>, StoreError> {
    let mut wakeups = Vec::new();
    while let Some(row) = rows.next()? {
        match row_to_wakeup(row) {
            Ok(wakeup) => wakeups.push(wakeup),
            Err(e) => {
                let session_id = row
                    .get_ref(0)
                    .ok()
                    .and_then(|id| id.as_str().ok())
                    .unwrap_or("(unreadable id)");
                if first_met_undecodable(session_id) {
                    store_log!(
                        Warn,
                        "Leaving the wake-up of session {session_id} out of {asked}, and of \
                         every read after it: its row cannot be decoded: {e}. The session is \
                         not woken and shows as not waiting until it arms a wake-up again. \
                         This is logged once."
                    );
                }
            }
        }
    }
    Ok(wakeups)
}

fn read_targets(
    conn: &Connection,
    targets: &[WakeupTarget],
) -> Result<Vec<Option<Session>>, StoreError> {
    targets
        .iter()
        .map(|target| Store::get_session_with_conn(conn, &target.session_id))
        .collect()
}

/// A row whose mode or targets cannot be read is a row this build cannot
/// act on. It reads as waiting on nothing in `all` mode rather than failing
/// the list, so one bad row does not stop every other wake-up; the service
/// drops a wake-up with no targets.
fn row_to_wakeup(row: &rusqlite::Row) -> rusqlite::Result<SessionWakeup> {
    let session_id: String = row.get(0)?;
    let mode_str: String = row.get(1)?;
    let targets_json: String = row.get(2)?;
    let mode = WakeupMode::parse(&mode_str).unwrap_or_else(|| {
        log::warn!("Wake-up for session {session_id} has an unknown mode: {mode_str}");
        WakeupMode::All
    });
    let targets = serde_json::from_str(&targets_json).unwrap_or_else(|e| {
        log::warn!("Wake-up for session {session_id} has unreadable targets: {e}");
        Vec::new()
    });
    Ok(SessionWakeup {
        session_id,
        mode,
        targets,
        check_in_at: row.get(3)?,
        created_at: row.get(4)?,
    })
}
