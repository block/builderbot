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
//! - The credential has been seen to work since, or this session is the
//!   one to find out ([`AuthResumes::confirm`], asked once the wait is
//!   over). The clustering condition cannot tell a refresh that failed for
//!   a moment from a sign-out, which also fails every session that is
//!   mid-turn, and someone who always has several sessions running would
//!   have every sign-out answered with a second agent per session. A
//!   `running` row shows only that a session has not failed yet. So the
//!   agent's other sessions on this machine are read for what they have
//!   recorded since the failure (`cluster`, which has the rules):
//!   - One was answered by its provider after this turn failed and has not
//!     been refused since: the credential works. A tool call or a finished
//!     turn counts. A tool result does not, nor the response to a Stop or
//!     to the cancel that makes way for a steered message, which the agent
//!     gives by itself. An answer followed by a refusal does not either: it
//!     can have been on its way since before the credential went.
//!   - Every one of them that still runs was refused as well. None of them
//!     makes a request while it waits, so none can show the others
//!     anything. The session refused first is resumed alone, as the probe,
//!     and the rest wait for what its fresh agent gets: an answer resumes
//!     them, a second refusal fails them with no agent started. So does
//!     the probe's run failing before its agent gets that far, refused
//!     during setup or not started at all: the probe is not handed on to
//!     the session refused next, which an agent that refuses a signed-out
//!     user at `session/load` would turn into a launch per session. So a
//!     sign-out costs the sessions it refuses together one agent launch
//!     between them, and after a refresh that failed for all of them at
//!     once every one of them is resumed.
//! - The session has not been resumed this way before. The resume prompt is
//!   stored as a user row, and a session whose transcript holds one is not
//!   given a second, in this run or a later one. No state is kept beyond the
//!   transcript.
//! - The session is local, and the agent has a session to load.
//!
//! The resume is a turn of the same run, as a `write_note` follow-up is. The
//! run waits ([`AuthResumes::wait_before`], on `startup_backoff`'s 30 to
//! 60 s), asks [`AuthResumes::confirm`], stores [`AUTH_RESUME_PROMPT`] as
//! the turn's prompt row, and connects again with `session/load`.
//!
//! The confirmation may have to ask more than once: the probe's answer, or
//! the next thing a session that is still working records, comes when it
//! comes. It asks every [`Asking::DEFAULT`]`.every` (5 s) for at most
//! [`Asking::DEFAULT`]`.within` (2 minutes) after the wait, so a session is
//! resumed or failed within 3 minutes of its turn failing. A probe has
//! begun by 30 s into that at the latest (its own wait is over then), which
//! leaves its fresh agent a minute and a half to start and be answered. A
//! session whose time runs out fails with the agent's error.
//!
//! Each ask reads the store on the blocking pool (`store_blocking`), not
//! on the session's thread. On the machine this is for, a read can wait
//! ten seconds and more for a store reader, and a read made inline would
//! keep the run from seeing a Stop, or the end of its two minutes, for as
//! long. Handed off, the ask is given up the moment either comes; the read
//! runs to its end on the pool and its answer is dropped.
//!
//! The failed connection has settled before any of this and its agent
//! process is gone, so the run holds no setup slot and no agent while it
//! waits or asks. A Stop or a quit ends the wait, and the asking, at once
//! and the run ends cancelled, with no prompt row written and no agent
//! started. The row stays `running` throughout. A resume that is not
//! confirmed is not spent: the session fails with the agent's error, as it
//! would have with no wait, and a later run of it may still be resumed.
//!
//! A second `auth_required`, on the resumed turn or any later one, is the
//! session's error, with the message it has always had.

mod cluster;

use std::sync::Arc;
use std::time::Duration;

use acp_client::AgentRunOutcome;
use tokio_util::sync::CancellationToken;

use self::cluster::{Peer, PeerRun, Reading};
use super::startup_backoff::{BackoffEnd, RetryBackoff};
use crate::store::{
    store_blocking, CredentialSigns, MessageRole, SessionStatus, SinceRefusal, Store,
};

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
    /// after the turn's failure, in all the time the session had to ask.
    CredentialNotSeenWorking,
    /// Another of the agent's sessions was resumed after the turn's failure
    /// and its fresh agent was refused as well.
    CredentialRefusedAgain,
    /// Another of the agent's sessions was resumed and its run failed
    /// before its fresh agent was answered or refused at the prompt.
    ResumeFoundNothing,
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
            Self::CredentialRefusedAgain => {
                "another session of the agent was resumed since the turn failed and was \
                 refused again"
            }
            Self::ResumeFoundNothing => {
                "another session of the agent was resumed and its run failed before its \
                 agent was answered by its provider, so nothing was found out, and the \
                 agent is not launched a second time to find out"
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

/// How [`AuthResumes::confirm`] asks: `every` so often, for `within` at the
/// most, counted from the end of the wait before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Asking {
    pub(super) every: Duration,
    pub(super) within: Duration,
}

impl Asking {
    /// Two minutes is what the slowest session of a cluster needs to hear
    /// from the probe: the probe's wait ends half a minute after its own at
    /// the latest (both wait 30 to 60 s, and the probe was refused first),
    /// and its fresh agent then has to get a setup slot, start, load the
    /// session and be answered. It is also all the longer a sign-out is
    /// reported late to a session with another still working beside it.
    /// Each ask is two short store reads, and one more for a session whose
    /// resume has ended, made on the blocking pool.
    pub(super) const DEFAULT: Self = Self {
        every: Duration::from_secs(5),
        within: Duration::from_secs(120),
    };
}

/// How [`AuthResumes::confirm`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Confirmed {
    /// Make the resume: store the prompt row and connect. `probe` says the
    /// resume is the one that finds out for a cluster refused whole, where
    /// otherwise another session has already shown the credential works.
    Resume { probe: bool },
    /// Make none: the turn's error stands.
    Declined,
    /// The session was stopped while it asked: make no further connection.
    Stopped,
}

/// What one ask read from the store ([`AuthResumes::read_signs`]).
#[derive(Debug)]
struct Surveyed {
    /// The agent's other sessions whose rows are `running` on this machine.
    running_rows: Vec<String>,
    /// The sessions read: this one first, then the others.
    ids: Vec<String>,
    /// What the transcript of each of `ids` last says of the credential.
    signs: Vec<CredentialSigns>,
    /// Those of `ids` that were sent their resume prompt and whose row has
    /// since ended in `error`.
    failed: Vec<String>,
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
    /// How the confirmation asks after that.
    asking: Asking,
}

impl AuthResumes {
    pub(super) fn for_run(remote: bool, fallback_provider: Option<&str>) -> Self {
        Self {
            remote,
            fallback_provider: fallback_provider.map(str::to_string),
            resumed: false,
            backoff: RetryBackoff::DEFAULT,
            asking: Asking::DEFAULT,
        }
    }

    /// Wait `backoff` before the resume, in place of
    /// [`RetryBackoff::DEFAULT`].
    #[cfg(test)]
    pub(super) fn with_backoff(mut self, backoff: RetryBackoff) -> Self {
        self.backoff = backoff;
        self
    }

    /// Ask as `asking` says, in place of [`Asking::DEFAULT`].
    #[cfg(test)]
    pub(super) fn with_asking(mut self, asking: Asking) -> Self {
        self.asking = asking;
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

    /// What one ask reads from the store, for [`Self::reading`]: the store
    /// half of an ask, with nothing of the run in it, so that it can be
    /// made on the blocking pool.
    ///
    /// The sessions read are this one, those that were working when the
    /// turn failed, whatever became of them since (one that finished its
    /// turn in the wait was answered to its end), and the agent's sessions
    /// running on this machine now, which adds one started during the wait:
    /// a first request that got through is the plainest sign there is.
    ///
    /// How a session's run ended is read only for one that was sent its
    /// resume prompt and no longer runs, which is the one case where it
    /// matters (`cluster::PeerRun::Failed`): at most the probe, as a rule.
    fn read_signs(
        store: &Store,
        session_id: &str,
        resume: &AuthResume,
    ) -> Result<Surveyed, Declined> {
        let unread = |what: &str, e: crate::store::StoreError| {
            log::warn!("Session {session_id}: could not read {what} ({e})");
            Declined::StoreUnread
        };
        let running_rows = store
            .other_running_local_session_ids_of_provider(&resume.provider, session_id)
            .map_err(|e| unread("the agent's other running sessions", e))?;
        let mut ids = vec![session_id.to_string()];
        ids.extend(resume.others_working.iter().cloned());
        for id in &running_rows {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        let signs = store
            .credential_signs(&ids, AUTH_REQUIRED_CODE, AUTH_RESUME_PROMPT)
            .map_err(|e| {
                unread(
                    "what the agent's sessions recorded since the turn failed",
                    e,
                )
            })?;
        let mut failed = Vec::new();
        for (id, signs) in ids.iter().zip(&signs).skip(1) {
            let resumed = signs
                .refused
                .is_some_and(|refusal| refusal.since == SinceRefusal::PromptSent);
            if !resumed || running_rows.contains(id) {
                continue;
            }
            let ended = store
                .get_session(id)
                .map_err(|e| unread("how a resumed session's run ended", e))?;
            if ended.is_some_and(|session| session.status == SessionStatus::Error) {
                failed.push(id.clone());
            }
        }
        Ok(Surveyed {
            running_rows,
            ids,
            signs,
            failed,
        })
    }

    /// What the agent's other sessions show of its credential, for the
    /// turn of `resume` (see `cluster`): the reading of what one ask read.
    ///
    /// A row recorded after the failure is evidence whoever wrote it, so an
    /// answer counts from a row no run of this process stands behind. Such
    /// a row counts for nothing else: left `running` by a process that
    /// died, it is not a session still working, and what it was last
    /// refused has nothing to do with this turn.
    ///
    /// A session whose run failed is a peer only if it was working when
    /// this turn failed (a row that is not `running` is read for no other
    /// reason), so its run failed after this turn did.
    fn reading(
        resume: &AuthResume,
        surveyed: Surveyed,
        is_running: &impl Fn(&str) -> bool,
    ) -> Reading {
        let Surveyed {
            running_rows,
            ids,
            signs,
            failed,
        } = surveyed;
        let own_refusal = signs
            .first()
            .and_then(|own| own.refused)
            .map(|refusal| refusal.at.id);
        let peers: Vec<Peer> = ids
            .into_iter()
            .zip(signs)
            .skip(1)
            .filter_map(|(id, signs)| {
                let running = running_rows.contains(&id) && is_running(&id);
                let answered_since = signs.refused.is_none()
                    && signs
                        .answered
                        .is_some_and(|answer| answer.created_at >= resume.failed_at);
                let known = running || resume.others_working.contains(&id);
                let run = if running {
                    PeerRun::Running
                } else if failed.contains(&id) {
                    PeerRun::Failed
                } else {
                    PeerRun::Ended
                };
                (known || answered_since).then_some(Peer {
                    session_id: id,
                    signs,
                    run,
                })
            })
            .collect();
        cluster::read(resume.failed_at, own_refusal, &peers)
    }

    /// The runner's decision once a connection's turn has ended:
    /// [`Self::judge`], logged. On `Some` the caller waits out
    /// [`Self::wait_before`] and asks [`Self::confirm`]; on
    /// [`Confirmed::Resume`] it takes the prompt from [`Self::store_prompt`]
    /// and connects again to load the resume's agent session, on
    /// [`Confirmed::Declined`] the turn's error stands, and on
    /// [`Confirmed::Stopped`] the run ends cancelled.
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
                     other sessions has shown its credential works meanwhile, or to find \
                     out if every one of them was refused too: {error}",
                    resume.others_working.len()
                );
                Some(resume)
            }
        }
    }

    /// Whether to make `resume` now that its wait is over: whether another
    /// session has shown the agent's credential works since the turn
    /// failed, or every other was refused too and this one is the probe
    /// (see the module docs and `cluster`). `is_running` is the registry's
    /// answer, as for [`Self::judge`].
    ///
    /// While nothing shows either way it asks again, every
    /// [`Asking::every`] for at most [`Asking::within`], and `cancel`, the
    /// session's Stop, ends that at once. Both hold however long the store
    /// takes: each ask reads on the blocking pool, and an ask still waiting
    /// for the store when the Stop comes, or when the time runs out, is
    /// given up. The last ask is the last to begin before the time runs
    /// out. Call it where [`Self::wait_before`] is called: the run holds no
    /// setup slot and no agent process while it asks.
    ///
    /// [`Confirmed::Resume`] spends the session's one resume, and the
    /// caller stores the prompt row and connects. On
    /// [`Confirmed::Declined`] nothing is spent and no agent is started:
    /// the caller lets the turn's error stand, and the session fails with
    /// the message it would have had with no wait. On
    /// [`Confirmed::Stopped`] nothing is spent either, and the caller makes
    /// no further connection.
    pub(super) async fn confirm(
        &mut self,
        store: &Arc<Store>,
        session_id: &str,
        resume: &AuthResume,
        is_running: impl Fn(&str) -> bool,
        cancel: &CancellationToken,
    ) -> Confirmed {
        let asking_since = tokio::time::Instant::now();
        let asking_until = asking_since + self.asking.within;
        let stopped = || {
            log::info!(
                "Session {session_id}: stopped {:.1}s into asking whether to resume the turn \
                 its agent ended with auth_required; no agent is started",
                asking_since.elapsed().as_secs_f64()
            );
            Confirmed::Stopped
        };
        let mut waiting_for: Option<cluster::Unsettled> = None;
        loop {
            if cancel.is_cancelled() {
                return stopped();
            }
            if tokio::time::Instant::now() >= asking_until {
                log::warn!(
                    "Session {session_id}: {:.0}s after its wait, {}",
                    self.asking.within.as_secs_f64(),
                    waiting_for.as_ref().map_or_else(
                        || "nothing has been read of the agent's other sessions".to_string(),
                        cluster::Unsettled::describe
                    )
                );
                return Self::declined(session_id, Declined::CredentialNotSeenWorking);
            }
            // The store half of the ask, off this thread: a read that waits
            // for a store reader must not keep the run from its Stop or
            // from the end of its time to ask.
            let read = store_blocking({
                let store = Arc::clone(store);
                let session_id = session_id.to_string();
                let resume = resume.clone();
                move || Self::read_signs(&store, &session_id, &resume)
            });
            let surveyed = tokio::select! {
                biased;
                _ = cancel.cancelled() => return stopped(),
                surveyed = read => surveyed,
                _ = tokio::time::sleep_until(asking_until) => {
                    log::warn!(
                        "Session {session_id}: {:.0}s after its wait, its last ask was still \
                         waiting for the store",
                        self.asking.within.as_secs_f64()
                    );
                    return Self::declined(session_id, Declined::CredentialNotSeenWorking);
                }
            };
            let reading = match surveyed {
                Ok(Ok(surveyed)) => Self::reading(resume, surveyed, &is_running),
                Ok(Err(why)) => return Self::declined(session_id, why),
                Err(e) => {
                    log::warn!(
                        "Session {session_id}: the read of the agent's other sessions did \
                         not finish ({e})"
                    );
                    return Self::declined(session_id, Declined::StoreUnread);
                }
            };
            let unsettled = match reading {
                Reading::SeenWorking { by } => {
                    log::info!(
                        "Session {session_id}: session {by} was answered by the agent's \
                         provider after this session's turn failed with auth_required; \
                         resuming the turn"
                    );
                    self.resumed = true;
                    return Confirmed::Resume { probe: false };
                }
                Reading::Probe { refused } => {
                    log::warn!(
                        "Session {session_id}: the agent's {refused} other session(s) were \
                         refused with auth_required as well and none has been answered since; \
                         this session was refused first, so it resumes its turn to find out \
                         whether the credential works, and the others wait for what its agent \
                         gets"
                    );
                    self.resumed = true;
                    return Confirmed::Resume { probe: true };
                }
                Reading::RefusedAgain { by } => {
                    log::warn!(
                        "Session {session_id}: session {by} was resumed after this session's \
                         turn failed and its fresh agent was refused with auth_required too"
                    );
                    return Self::declined(session_id, Declined::CredentialRefusedAgain);
                }
                Reading::ResumeFailed { by } => {
                    log::warn!(
                        "Session {session_id}: session {by} was resumed and its run failed \
                         with nothing recorded of its fresh agent's provider: refused during \
                         setup, or not started"
                    );
                    return Self::declined(session_id, Declined::ResumeFoundNothing);
                }
                Reading::NothingToWaitFor => {
                    return Self::declined(session_id, Declined::CredentialNotSeenWorking);
                }
                Reading::Unsettled(unsettled) => unsettled,
            };
            let left = asking_until.saturating_duration_since(tokio::time::Instant::now());
            if waiting_for.as_ref() != Some(&unsettled) {
                log::info!(
                    "Session {session_id}: not resuming the turn its agent ended with \
                     auth_required yet: {}; asking again every {:.0}s for {:.0}s more at most",
                    unsettled.describe(),
                    self.asking.every.as_secs_f64(),
                    left.as_secs_f64()
                );
                waiting_for = Some(unsettled);
            }
            // A Stop ends the sleep, and the top of the loop ends the run,
            // as it does once the time to ask has run out.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = tokio::time::sleep(self.asking.every.min(left)) => {}
            }
        }
    }

    fn declined(session_id: &str, why: Declined) -> Confirmed {
        log::warn!(
            "Session {session_id}: not resuming the turn its agent ended with auth_required: \
             {}; the session fails with the agent's error",
            why.describe()
        );
        Confirmed::Declined
    }

    /// Sit out the wait before the resume's connection (see
    /// `startup_backoff`), which `cancel`, the session's Stop, ends at once.
    ///
    /// Call it with the failed connection settled: the run then holds no
    /// setup slot and no agent process while it waits. On
    /// [`BackoffEnd::Stopped`] the caller makes no further connection; on
    /// [`BackoffEnd::Elapsed`] it asks [`Self::confirm`], which may wait
    /// further on the same terms.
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
mod tests;
