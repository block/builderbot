//! What a woken session is told: one line per session it was waiting on,
//! and what to do next.
//!
//! The message is built when the wake-up is delivered, from the rows as they
//! are then, so it never reports a state that has since moved. It is compact
//! on purpose: a line per target, not its result. The agent reads the
//! results it wants with `wait_for_repo_session`, which returns at once for
//! a session that has ended, so a wake-up for many sessions does not flood
//! its context.
//!
//! The same per-session summary backs the reply of the tool that arms a
//! wake-up, so "already ended" there and the wake-up message here describe
//! a session the same way.

use crate::launch_resume::AnswerGate;
use crate::project_mcp::wakeup_target::{handle_for_target, state_name};
use crate::store::{
    Session, SessionStatus, SessionWakeup, Store, WakeupArtifactKind, WakeupMode, WakeupTarget,
};

use super::evaluate::{target_ended, WakeReason};

/// The tag around the wake-up message. A block of its own, like `<action>`,
/// so the app can show it as a context card and keep it out of a row's
/// subtitle.
pub(crate) const WAKE_UP_TAG: &str = "wake-up";

/// Whether `prompt` is a wake-up message: the prompt of a run Staged started
/// to deliver a wake-up ([`build_wake_up_message`]).
pub(crate) fn is_wake_up_message(prompt: &str) -> bool {
    prompt
        .trim_start()
        .strip_prefix('<')
        .and_then(|rest| rest.strip_prefix(WAKE_UP_TAG))
        .is_some_and(|rest| rest.starts_with('>'))
}

/// The state reported for a target whose session row no longer exists.
pub(crate) const DELETED_STATE: &str = "deleted";

/// How much of a session's error message a summary line carries.
const ERROR_PREVIEW_MAX_CHARS: usize = 300;

/// One target session as a wake-up reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetSummary {
    /// The handle `start_repo_session` returned for the session.
    pub(crate) repo_session_id: String,
    /// `note`, `commit` or `review`.
    pub(crate) artifact_type: &'static str,
    /// The repo the session works in (`org/repo`, with its subpath when it
    /// has one), and the branch when the project has several branches of
    /// that repo: the repo alone does not say which one the session is on
    /// then. `None` when the session or its branch is gone.
    pub(crate) repo: Option<String>,
    /// The state as the repo-session tools name it, or [`DELETED_STATE`].
    pub(crate) state: &'static str,
    /// Whether the wake-up counts the session as ended
    /// ([`target_ended`]).
    pub(crate) ended: bool,
    pub(crate) completion_reason: Option<String>,
    /// The session's error message, shortened. Not reported for a completed
    /// session: the only message such a row carries is a sweep's own marker.
    pub(crate) error_message: Option<String>,
    /// `#note:<id>`, `#commit:<sha>` or `#review:<id>`, when the artifact has
    /// something to show: a note with a body, a commit with a sha, a review
    /// that finished.
    pub(crate) artifact_reference: Option<String>,
    /// A quit ended the session and launch resume may still restart it.
    pub(crate) awaiting_relaunch_answer: bool,
    /// When (ms) the session last showed signs of life: its row's last
    /// write or its latest reply, whichever is later.
    pub(crate) last_activity_at: Option<i64>,
}

impl TargetSummary {
    /// The summary as one line of the wake-up message: a list item. `now`
    /// (ms) dates the last activity of a session that has not ended.
    pub(crate) fn line(&self, now: i64) -> String {
        format!("- {}", self.describe(now))
    }

    /// The summary without the list marker: an entry in the reply of the
    /// tool that arms a wake-up, which lists sessions as an array.
    pub(crate) fn describe(&self, now: i64) -> String {
        let mut what = self.artifact_type.to_string();
        if let Some(repo) = &self.repo {
            what.push_str(" in ");
            what.push_str(repo);
        }
        let mut line = format!("`{}` ({what}): {}", self.repo_session_id, self.state);
        if let Some(reason) = &self.completion_reason {
            line.push_str(&format!(", reason `{reason}`"));
        }
        if let Some(error) = &self.error_message {
            line.push_str(&format!(", error: {error}"));
        }
        if self.awaiting_relaunch_answer {
            line.push_str(
                "; Staged was closed while it ran and it may be restarted, so this is not its \
                 final state",
            );
        } else if !self.ended {
            if let Some(at) = self.last_activity_at {
                line.push_str(&format!(", last activity {}", ago(now, at)));
            }
        }
        if let Some(reference) = &self.artifact_reference {
            line.push_str(&format!(", result: {reference}"));
        }
        line
    }
}

/// `at` relative to `now`, to the nearest unit a reader needs.
fn ago(now: i64, at: i64) -> String {
    let minutes = (now - at).max(0) / 60_000;
    match minutes {
        0 => "under a minute ago".to_string(),
        1 => "1 minute ago".to_string(),
        2..=119 => format!("{minutes} minutes ago"),
        _ => format!("{} hours ago", minutes / 60),
    }
}

/// Collapse whitespace and cut to [`ERROR_PREVIEW_MAX_CHARS`], so an error
/// with a stack trace stays on its line.
fn error_preview(message: &str) -> String {
    let normalized = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut preview: String = normalized.chars().take(ERROR_PREVIEW_MAX_CHARS).collect();
    if normalized.chars().count() > ERROR_PREVIEW_MAX_CHARS {
        preview.push_str("...");
    }
    preview
}

fn repo_label(store: &Store, session: &Session) -> Option<String> {
    let branch = store
        .get_branch(session.branch_id.as_deref()?)
        .ok()
        .flatten()?;
    let repo = store
        .get_project_repo(branch.project_repo_id.as_deref()?)
        .ok()
        .flatten()?;
    // A branch read that fails leaves the label as it is for a repo with
    // one branch: the line still names the session and its repo.
    let has_siblings = store
        .list_branches_for_project(&branch.project_id)
        .is_ok_and(|branches| {
            branches.iter().any(|other| {
                other.id != branch.id && other.project_repo_id.as_deref() == Some(repo.id.as_str())
            })
        });
    let mut label = match repo.subpath.as_deref().filter(|s| !s.is_empty()) {
        Some(subpath) => format!("{} ({subpath})", repo.github_repo),
        None => repo.github_repo,
    };
    if has_siblings {
        label.push_str(&format!(", branch `{}`", branch.branch_name));
    }
    Some(label)
}

/// The reference to the artifact a target's handle names, when it has
/// something to show and is the target session's own.
///
/// The kind and the id come from the handle, which the agent supplies, and
/// only the handle's session is checked when a wake-up is armed
/// (`arm::arm`). A handle that pairs the caller's own session with some
/// other artifact's id would otherwise have this confirm that the artifact
/// exists and has content. An artifact that is not the session's gets no
/// reference, as if it had nothing to show.
fn artifact_reference(store: &Store, target: &WakeupTarget) -> Option<String> {
    let owned = |session_id: Option<&str>| session_id == Some(target.session_id.as_str());
    match target.artifact_kind {
        WakeupArtifactKind::Note => store
            .get_note(&target.artifact_id)
            .ok()
            .flatten()
            .filter(|note| owned(note.session_id.as_deref()) && !note.content.is_empty())
            .map(|note| format!("#note:{}", note.id)),
        WakeupArtifactKind::Commit => store
            .get_commit(&target.artifact_id)
            .ok()
            .flatten()
            .filter(|commit| owned(commit.session_id.as_deref()))
            .and_then(|commit| commit.sha)
            .map(|sha| format!("#commit:{sha}")),
        WakeupArtifactKind::Review => store
            .get_review(&target.artifact_id)
            .ok()
            .flatten()
            .filter(|review| owned(review.session_id.as_deref()) && review.completed_at.is_some())
            .map(|review| format!("#review:{}", review.id)),
    }
}

/// Summarise one target from the session row a decision was made on
/// (`None` for a deleted session). The artifact and the repo are read now;
/// they do not decide anything.
pub(crate) fn summarize_target(
    store: &Store,
    target: &WakeupTarget,
    session: Option<&Session>,
    gate: &AnswerGate,
) -> TargetSummary {
    let repo_session_id = handle_for_target(target).unwrap_or_else(|e| {
        // Encoding three strings does not fail; the session id still names
        // the session if it ever did.
        log::warn!("[session_wakeups] could not encode a repo session handle: {e}");
        target.session_id.clone()
    });
    let ended = target_ended(session, gate);
    let last_reply_at = session.and_then(|session| {
        store
            .session_chat_activity(&session.id)
            .ok()
            .and_then(|(last_reply_at, _read_at)| last_reply_at)
    });
    TargetSummary {
        repo_session_id,
        artifact_type: target.artifact_kind.as_str(),
        repo: session.and_then(|session| repo_label(store, session)),
        state: session.map_or(DELETED_STATE, |session| state_name(session.status.clone())),
        ended,
        completion_reason: session
            .and_then(|session| session.completion_reason.as_ref())
            .map(|reason| reason.as_str().to_string()),
        error_message: session
            .filter(|session| session.status != SessionStatus::Completed)
            .and_then(|session| session.error_message.as_deref())
            .map(error_preview),
        artifact_reference: session.and_then(|_| artifact_reference(store, target)),
        awaiting_relaunch_answer: session.is_some_and(|session| gate.awaits_answer(session)),
        last_activity_at: session.map(|session| {
            session
                .updated_at
                .max(session.created_at)
                .max(last_reply_at.unwrap_or(0))
        }),
    }
}

/// [`summarize_target`] for a wake-up's targets and the session rows read
/// for them, in the same order.
pub(crate) fn summarize_targets(
    store: &Store,
    targets: &[WakeupTarget],
    sessions: &[Option<Session>],
    gate: &AnswerGate,
) -> Vec<TargetSummary> {
    targets
        .iter()
        .zip(sessions)
        .map(|(target, session)| summarize_target(store, target, session.as_ref(), gate))
        .collect()
}

/// The message a woken session gets as its next prompt.
///
/// `note_guidance` is the note-revision guidance for the session
/// (`session_commands::note_revision_guidance`). It is part of the message
/// because the resume sends the prompt as it is, with none of Staged's
/// instructions re-attached, and a turn that does not call `write_note` on a
/// note that already has a body silently keeps the old note.
pub(crate) fn build_wake_up_message(
    wakeup: &SessionWakeup,
    reason: WakeReason,
    summaries: &[TargetSummary],
    now: i64,
    note_guidance: &str,
) -> String {
    let opening = match (reason, wakeup.mode) {
        (WakeReason::TargetsEnded, WakeupMode::All) => {
            "Staged started this turn because every repo session you asked to be woken for has \
             ended. Nobody typed this message."
        }
        (WakeReason::TargetsEnded, WakeupMode::Any) => {
            "Staged started this turn because at least one of the repo sessions you asked to be \
             woken for has ended. Nobody typed this message."
        }
        (WakeReason::CheckIn, WakeupMode::All) => {
            "Staged started this turn to check in: you asked to be woken when every one of these \
             repo sessions had ended, and they have not all ended yet. Nobody typed this message."
        }
        (WakeReason::CheckIn, WakeupMode::Any) => {
            "Staged started this turn to check in: you asked to be woken when any of these repo \
             sessions ended, and none has ended yet. Nobody typed this message."
        }
    };
    let lines = summaries
        .iter()
        .map(|summary| summary.line(now))
        .collect::<Vec<_>>()
        .join("\n");
    let any_unfinished = summaries.iter().any(|summary| !summary.ended);
    let next = match (reason, any_unfinished) {
        (WakeReason::CheckIn, _) => {
            "This wake-up is used up. Decide what to do about the sessions that have not ended: \
             to keep waiting, call `wake_when_repo_sessions_end` again with their handles before \
             you end this turn, or Staged will not start another turn for them; or stop one with \
             `cancel_repo_session`, or tell the user what is holding things up. A session that \
             is `paused`, `queued` or `disconnected` may be waiting on something only the user \
             can fix."
        }
        (WakeReason::TargetsEnded, true) => {
            "This wake-up is used up. Some of the sessions above have not ended: if you need \
             them, call `wake_when_repo_sessions_end` again with their handles before you end \
             this turn, or Staged will not start another turn for them."
        }
        (WakeReason::TargetsEnded, false) => {
            "This wake-up is used up. If you start more repo sessions that will take a while, \
             call `wake_when_repo_sessions_end` for them before you end this turn."
        }
    };
    format!(
        "<{WAKE_UP_TAG}>\n\
{opening}\n\
\n\
The repo sessions, as they are now:\n\
{lines}\n\
\n\
To read a session's full result, call `wait_for_repo_session` with its handle; it returns at once \
for a session that has ended. {next}\n\
\n\
Then bring this session's note up to date with what you now know, and say in it which sessions \
are still running if any are.\n\
\n\
{note_guidance}\n\
</{WAKE_UP_TAG}>"
    )
}
