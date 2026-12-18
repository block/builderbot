//! The `commit_mode` parameter of `start_repo_session`, and what the tools
//! say about the mode a session runs in.
//!
//! A commit session can be asked to run *independent*: implemented in a
//! worktree of its own, in parallel with the branch's other sessions,
//! and landed on the branch in the order the sessions were started (see
//! `store::IndependentPhase`). The project session cannot see whether a
//! branch can take that. It names a repository and a branch of it, not
//! where the branch lives, and has no say over the agent. So where the
//! mode is unavailable the session runs serially and the tool's result
//! says so, instead of the call failing
//! (`session_commands::resolve_commit_mode_or_serial`).
//!
//! The mode is about one branch. A repository with several branches in
//! the project has a worktree and a queue for each, so sessions on
//! different branches run side by side in either mode.

use std::sync::Arc;

use rmcp::schemars;
use serde_json::Value;

use super::RepoSessionOutcome;
use crate::session_commands::{
    resolve_commit_mode_or_serial, BranchSessionType, CommitMode, ResolvedCommitMode,
};
use crate::store::{Session, Store};

/// How a commit session runs beside the branch's other sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum RepoSessionCommitMode {
    /// In the branch's own worktree, one session at a time, in the order
    /// started. The default.
    Serial,
    /// Implemented in a private worktree, in parallel with the branch's
    /// other sessions, then landed on the branch in the order started.
    Independent,
}

impl From<RepoSessionCommitMode> for CommitMode {
    fn from(mode: RepoSessionCommitMode) -> Self {
        match mode {
            RepoSessionCommitMode::Serial => CommitMode::Serial,
            RepoSessionCommitMode::Independent => CommitMode::Independent,
        }
    }
}

/// The mode a call asked for, checked against the outcome it asked for.
///
/// Only a commit session has commits to land, so asking a note or a review
/// to run independent is a mistake in the call. It is refused before
/// anything is created, with what to change.
pub(super) fn requested_commit_mode(
    outcome: &RepoSessionOutcome,
    commit_mode: Option<RepoSessionCommitMode>,
) -> Result<Option<CommitMode>, String> {
    let requested = commit_mode.map(CommitMode::from);
    if requested == Some(CommitMode::Independent) && !matches!(outcome, RepoSessionOutcome::Commit)
    {
        return Err(
            "Error: `commit_mode: \"independent\"` is only valid with `expected_outcome: \
             \"commit\"`. A note or a review makes no commit to land. Call again without \
             `commit_mode`."
                .to_string(),
        );
    }
    Ok(requested)
}

/// The mode the session runs in and the provider that goes on its row.
///
/// `provider` is the one the session would be queued with. A call that did
/// not ask for independent gets it back untouched.
pub(super) async fn resolve(
    store: &Arc<Store>,
    branch_id: &str,
    requested: Option<CommitMode>,
    provider: Option<String>,
) -> Result<ResolvedCommitMode, String> {
    resolve_commit_mode_or_serial(
        Arc::clone(store),
        branch_id.to_string(),
        BranchSessionType::Commit,
        requested,
        provider,
    )
    .await
}

/// Add the mode to a `start_repo_session` result, for a call that asked
/// for independent. Any other call's result is left as it is.
///
/// `commit_mode` is the mode the session runs in. When that is not the one
/// asked for, `commit_mode_note` says why, and the `message` the agent
/// reads first says it too.
pub(super) fn describe_in_start_result(
    result: &mut Value,
    requested: Option<CommitMode>,
    resolved: &ResolvedCommitMode,
) {
    if requested != Some(CommitMode::Independent) {
        return;
    }
    result["commit_mode"] = Value::String(resolved.mode.as_str().to_string());
    let about_mode = match resolved.serial_fallback_reason.as_deref() {
        Some(reason) => {
            let note = format!(
                "{reason}, so this session runs serially: in the branch's own worktree, \
                 after the sessions started before it on that branch."
            );
            result["commit_mode_note"] = Value::String(note.clone());
            note
        }
        None => "The session implements in its own worktree, in parallel, and then waits its \
                 turn to land its commits on the branch: it reports `queued` again after it \
                 has been `running`, with `phase` saying where it is."
            .to_string(),
    };
    let message = result["message"].as_str().unwrap_or_default();
    result["message"] = Value::String(format!("{message} {about_mode}"));
}

/// Add an independent session's phase to a session payload.
///
/// The state alone does not say where such a session is: it is `queued`
/// before it starts and again while it waits to land, and `running` while
/// it implements and again while it lands. A serial session has no phase
/// and its payload gains nothing.
pub(super) fn describe_phase(payload: &mut Value, session: &Session) {
    if let Some(phase) = session.independent_phase {
        payload["phase"] = Value::String(phase.as_str().to_string());
    }
}

#[cfg(test)]
mod tests;
