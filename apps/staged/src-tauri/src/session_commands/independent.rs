//! Starting the implementation of an independent commit session.
//!
//! An independent commit session implements its change in a side worktree
//! of its own, beside whatever else its branch is doing, and lands the
//! result through the branch's queue afterwards (see
//! [`store::IndependentPhase`]). This module is the first half: the mode a
//! start asks for ([`CommitMode`]), the side worktree and what is done in it
//! before the agent starts ([`prepare_side_worktree`]), the paragraph the
//! prompt gains ([`implementation_guidance`]), and the start of a row that
//! waited on the queue for a parallel slot ([`start_queued_implementation`]).
//!
//! That last start is also how a serial session that was waiting on the
//! queue is started once it is turned into an independent one
//! (`convert`, "Start in parallel"): the claim it is handed converts the
//! row as it takes it.
//!
//! Both ways in end in the same place. A start that finds a parallel slot
//! free inserts its row `running` and finishes behind its response, like
//! any immediate branch start (`complete_running_branch_session_start`). A
//! queued row is claimed by the drain and then handed to that same second
//! phase. The worktree is made there, after the row is `running`, because
//! making it is slow: a checkout, then the branch's prerun actions, which
//! can be a dependency install. A drain that waited for that before its
//! claim would hold the whole branch's queue for as long.
//!
//! The end of the implementation turn is the runner's
//! (`session_runner::independent`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{
    branch_session_start_still_owned, complete_running_branch_session_start,
    extract_launch_context, fail_claimed_queued_start, new_pending_branch_start_agent_id,
    resolve_branch_session_target, BranchSessionScheduleKind, BranchSessionTarget,
    BranchSessionType, CreatedBranchSession, QueuedSessionClaim, QueuedSessionStart,
};
use crate::git;
use crate::session_runner;
use crate::store::{self, Store};

/// How a commit session runs on its branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitMode {
    /// In the branch's own worktree, one at a time, in the order started.
    #[default]
    Serial,
    /// Implemented in a side worktree, in parallel with the branch's other
    /// work, then landed through the branch's queue.
    Independent,
}

impl CommitMode {
    /// The wire spelling, as the mode deserializes.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            CommitMode::Serial => "serial",
            CommitMode::Independent => "independent",
        }
    }

    /// The schedule kind a start in this mode asks the branch for.
    pub(super) fn schedule_kind(
        self,
        session_type: &BranchSessionType,
    ) -> BranchSessionScheduleKind {
        match self {
            CommitMode::Serial => session_type.schedule_kind(),
            CommitMode::Independent => BranchSessionScheduleKind::IndependentImplement,
        }
    }
}

/// What a request to run a note, a review or a pipeline in parallel is
/// told: they make no commit of their own to land.
pub(super) const ONLY_A_COMMIT_SESSION_RUNS_IN_PARALLEL: &str =
    "Only a commit session can run in parallel";

/// Why `branch` cannot take an independent commit session, if it cannot.
///
/// A remote branch has one clone on its workstation and no worktrees, so
/// there is nowhere to implement beside it. The harness is the other half
/// of the answer: see [`independent_mode_availability`].
pub(crate) fn independent_mode_refusal(branch: &store::Branch) -> Option<&'static str> {
    branch
        .workspace_name
        .is_some()
        .then_some("Running a commit session in parallel is not available on a remote branch")
}

/// Whether a commit session on a branch can be an independent one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndependentModeAvailability {
    /// It can, run by this harness.
    Available { provider: String },
    /// It cannot. The sentence says why, for the user or the calling agent.
    Unavailable(String),
}

/// Whether a commit session on `branch`, run by `provider`, can be an
/// independent one.
///
/// Two things rule it out: a remote branch ([`independent_mode_refusal`]),
/// and a harness that has not passed the two-directory test, so nothing
/// says it can land its commits from its side worktree
/// (`acp_client::supports_independent_sessions`).
///
/// A session started with no provider runs on the first one installed,
/// which the runner works out when the session starts. That is too late to
/// decide a mode by, so `first_installed` is asked for it here, and only
/// here: it probes every known agent through a login shell. The answer is
/// returned so the caller can put it on the row, which makes the harness
/// that was checked the one that runs.
pub(crate) fn independent_mode_availability(
    branch: &store::Branch,
    provider: Option<&str>,
    first_installed: impl FnOnce() -> Option<String>,
) -> IndependentModeAvailability {
    use IndependentModeAvailability::{Available, Unavailable};

    if let Some(refusal) = independent_mode_refusal(branch) {
        return Unavailable(refusal.to_string());
    }
    let Some(provider) = super::explicit_provider_id(provider).or_else(first_installed) else {
        return Unavailable(
            "Running a commit session in parallel is not available: no installed agent was found"
                .to_string(),
        );
    };
    if !acp_client::supports_independent_sessions(&provider) {
        return Unavailable(format!(
            "Running a commit session in parallel is not available with the `{provider}` agent"
        ));
    }
    Available { provider }
}

/// The first installed provider, which is what a session started without
/// one runs on (see `start_session`). Probes through login shells, so it
/// belongs on a blocking thread.
pub(super) fn first_installed_provider() -> Option<String> {
    crate::agent::discover_providers()
        .into_iter()
        .next()
        .map(|provider| provider.id)
}

/// What a start runs as: its mode, and the provider that goes on its row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedCommitMode {
    pub mode: CommitMode,
    /// The provider the start was given. An independent session always has
    /// one: where none was given, the one it would have run on anyway.
    pub provider: Option<String>,
    /// Why a start that asked for independent runs serially instead. Only
    /// [`UnavailableMode::RunSerially`] sets it.
    pub serial_fallback_reason: Option<String>,
}

/// What a start that asked for independent does where the mode is not
/// available (see [`independent_mode_availability`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnavailableMode {
    /// Fail with the reason. For the app's own clients, which do not offer
    /// the mode where it is unavailable.
    Refuse,
    /// Run the session serially and report the reason. For a caller that
    /// cannot tell beforehand: a project session's `start_repo_session`
    /// and `stagedctl`.
    RunSerially,
}

/// The mode a start runs in, from what it asked for.
///
/// Asking for nothing is serial. Asking for independent is refused for a
/// note or a review, which make no commit to land, whatever `unavailable`
/// says: that is a mistake in the request, not something about the branch.
/// On a branch or a harness that cannot take the mode, `unavailable`
/// decides between an error and a serial session.
pub(crate) fn resolve_commit_mode_with(
    store: &Store,
    branch_id: &str,
    session_type: &BranchSessionType,
    requested: Option<CommitMode>,
    provider: Option<String>,
    unavailable: UnavailableMode,
    first_installed: impl FnOnce() -> Option<String>,
) -> Result<ResolvedCommitMode, String> {
    let serial = |provider, serial_fallback_reason| ResolvedCommitMode {
        mode: CommitMode::Serial,
        provider,
        serial_fallback_reason,
    };
    match requested.unwrap_or_default() {
        CommitMode::Serial => Ok(serial(provider, None)),
        CommitMode::Independent => {
            if !matches!(session_type, BranchSessionType::Commit) {
                return Err(ONLY_A_COMMIT_SESSION_RUNS_IN_PARALLEL.to_string());
            }
            let branch = store
                .get_branch(branch_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
            match independent_mode_availability(&branch, provider.as_deref(), first_installed) {
                IndependentModeAvailability::Available { provider } => Ok(ResolvedCommitMode {
                    mode: CommitMode::Independent,
                    provider: Some(provider),
                    serial_fallback_reason: None,
                }),
                IndependentModeAvailability::Unavailable(reason) => match unavailable {
                    UnavailableMode::Refuse => Err(reason),
                    UnavailableMode::RunSerially => Ok(serial(provider, Some(reason))),
                },
            }
        }
    }
}

/// [`resolve_commit_mode_with`] against the installed agents.
pub(super) fn resolve_commit_mode(
    store: &Store,
    branch_id: &str,
    session_type: &BranchSessionType,
    requested: Option<CommitMode>,
    provider: Option<String>,
    unavailable: UnavailableMode,
) -> Result<ResolvedCommitMode, String> {
    resolve_commit_mode_with(
        store,
        branch_id,
        session_type,
        requested,
        provider,
        unavailable,
        first_installed_provider,
    )
}

/// The mode a commit session runs in for a caller that runs it serially
/// where it cannot be independent ([`UnavailableMode::RunSerially`]).
///
/// Off the async runtime, because a request without a provider looks for
/// the installed agents. The caller starts the session with the mode and
/// the provider this returns, and tells whoever asked about
/// `serial_fallback_reason`.
pub(crate) async fn resolve_commit_mode_or_serial(
    store: Arc<Store>,
    branch_id: String,
    session_type: BranchSessionType,
    requested: Option<CommitMode>,
    provider: Option<String>,
) -> Result<ResolvedCommitMode, String> {
    // Nothing to look up, so nothing to leave the runtime for.
    if requested.unwrap_or_default() == CommitMode::Serial {
        return Ok(ResolvedCommitMode {
            mode: CommitMode::Serial,
            provider,
            serial_fallback_reason: None,
        });
    }
    tauri::async_runtime::spawn_blocking(move || {
        resolve_commit_mode(
            &store,
            &branch_id,
            &session_type,
            requested,
            provider,
            UnavailableMode::RunSerially,
        )
    })
    .await
    .map_err(|e| format!("Failed to resolve the commit mode: {e}"))?
}

/// The directory an independent session's agent runs in: its side worktree
/// (named by the session id, see [`git::independent_worktree_path_for`])
/// plus the repository subpath, as a serial session's is the branch's
/// worktree plus the subpath.
///
/// A function of the ids alone, so the row can carry it before the
/// worktree exists.
pub(super) fn independent_session_working_dir(
    store: &Store,
    project: &store::Project,
    branch: &store::Branch,
    session_id: &str,
) -> Result<PathBuf, String> {
    let side_worktree = git::independent_worktree_path_for(&branch.project_id, session_id)
        .map_err(|e| e.to_string())?;
    Ok(crate::branches::local_branch_session_working_dir(
        store,
        project,
        branch,
        side_worktree,
    ))
}

/// [`independent_session_working_dir`] for a session of `branch_id`, as the
/// text a row carries it in.
///
/// For the claims that put a row into the implementing phase without
/// having inserted it there: the claim of an implementation that waited on
/// the queue, and the conversion of a queued serial session. Both write it
/// with the claim, so the row is never `running` in that phase without it
/// (see [`missing_side_worktree_refusal`]). Store reads only.
pub(super) fn implementation_working_dir(
    store: &Store,
    branch_id: &str,
    session_id: &str,
) -> Result<String, String> {
    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
    let project = store
        .get_project(&branch.project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Project not found: {}", branch.project_id))?;
    Ok(
        independent_session_working_dir(store, &project, &branch, session_id)?
            .to_string_lossy()
            .into_owned(),
    )
}

/// Why an independent commit session that is still implementing cannot be
/// continued where it stopped, when its side worktree is why: there is no
/// directory to run its agent in, or not one that is ready for it.
///
/// A session whose worktree could not be created never got a base commit
/// and never reached its agent, so nothing of it is left to continue. One
/// that has a base lost its worktree later. Neither is made again here: a
/// continued turn sends only what the user wrote, not the task the session
/// was started with, and what a lost worktree held is gone with it.
///
/// A session with no base whose directory is there was stopped while git
/// was still making its worktree. That passes: the start that was making
/// it records the base once the worktree is whole
/// ([`make_side_worktree`]), and the session can be continued from then.
/// For a session continued after it landed it is a restart about to be
/// taken back (`restart::give_up`), after which the session can be
/// continued again. Until then the directory may be half made, and a turn
/// run in it would have no base to be landed from.
///
/// The answer is read from the row's working directory, so every write
/// that puts a row into this phase names it: the two inserts' immediate
/// one, and the claims of a queued implementation and of a conversion
/// (see [`implementation_working_dir`]). The one row without it is an
/// implementation that was stopped while it still waited on the queue,
/// which was never claimed. It has no worktree, and is told so without a
/// path.
pub(super) fn missing_side_worktree_refusal(session: &store::Session) -> Option<String> {
    if session.independent_phase != Some(store::IndependentPhase::Implementing) {
        return None;
    }
    let has_base = session.independent_base_sha.is_some();
    // An empty path names no directory, so it is never on disk.
    let on_disk = Path::new(&session.working_dir).is_dir();
    // The directory in question, where the row names one.
    let at = match session.working_dir.as_str() {
        "" => String::new(),
        path => format!(" ({path})"),
    };
    Some(match (has_base, on_disk) {
        (true, true) => return None,
        (false, false) => format!(
            "the session's private worktree was never created{at}, so it has nothing to \
             continue from; start a new session instead"
        ),
        (false, true) => format!(
            "the session's private worktree was still being prepared when it stopped{at}; \
             try again in a moment, or start a new session instead"
        ),
        (true, false) => format!(
            "the session's private worktree is gone{at}, and the work it held with it; start \
             a new session instead"
        ),
    })
}

/// Whether a queued row is an independent session waiting for its turn to
/// integrate.
///
/// A start path hands such a row to `integration::start_queued_integration`
/// before any other. It has a conversation to load, and the path for
/// re-queued rows would otherwise resume it with the prompt for a session a
/// quit cut off.
pub(super) fn waits_for_integration(session: &store::Session) -> bool {
    session.independent_phase == Some(store::IndependentPhase::AwaitingIntegration)
}

/// The paragraph an independent session's implementation prompt gains over
/// the ordinary commit prompt: where the agent is, and what it has to leave
/// behind for its commits to be landed later.
pub(super) fn implementation_guidance(base_sha: &str) -> String {
    format!(
        "You are working in a private git worktree created for this session, on a detached \
         HEAD at commit {base_sha}. The branch itself is checked out in a different worktree, \
         and other sessions may change it while you work; you will not see their changes here.\n\
         - Commit everything that is meant to land and leave this worktree clean when you \
         finish. More than one commit is fine.\n\
         - Do not create, switch or delete branches, do not push, and do not write to any \
         other worktree.\n\
         \n\
         When you are done, Staged will ask you later, in this conversation, to apply your \
         commits to the branch."
    )
}

/// Make the side worktree of an independent session that is starting, and
/// get it ready for the agent: created at the branch's tip, the base
/// recorded on the row, and the branch's prerun actions run in it.
///
/// Returns the target the rest of the start uses in place of `target`: the
/// same branch, with the working directory in the side worktree. `None`
/// means the row stopped being this start's while the worktree was made
/// (it was stopped, resumed or deleted), so there is nothing to start.
///
/// Runs on the task that finishes the start, after the row is `running`
/// under a liveness hold, never before a claim: see the module doc.
///
/// The worktree is left in place when the start does not go on. It belongs
/// to the session row, and a stopped or failed session keeps it. Only a
/// row deleted while git worked has its worktree removed, because the
/// delete had nothing to remove yet (see [`make_side_worktree`]).
pub(super) async fn prepare_side_worktree(
    store: &Arc<Store>,
    app_handle: &tauri::AppHandle,
    target: &BranchSessionTarget,
    session_id: &str,
    start_agent_id: &str,
    provider: Option<&str>,
) -> Result<Option<BranchSessionTarget>, String> {
    let branch = &target.branch;
    let Some(created) = make_side_worktree(store, branch, session_id, start_agent_id).await? else {
        return Ok(None);
    };

    // A fresh checkout has no installed dependencies. A failure here is the
    // agent's to work around, as it is for the branch's own setup.
    let still_wanted =
        || branch_session_start_still_owned(store, session_id, start_agent_id).unwrap_or(false);
    match crate::branches::run_prerun_actions_in_independent_worktree(
        store,
        app_handle,
        &branch.id,
        &created.path,
        provider,
        &still_wanted,
    )
    .await
    {
        Ok(count) => {
            log::info!("Session {session_id}: ran {count} prerun actions in its worktree")
        }
        Err(e) => log::warn!("Session {session_id}: prerun actions in its worktree failed: {e}"),
    }

    Ok(Some(BranchSessionTarget {
        branch: branch.clone(),
        project: target.project.clone(),
        working_dir: crate::branches::local_branch_session_working_dir(
            store,
            &target.project,
            branch,
            created.path,
        ),
        independent_base_sha: Some(created.base_sha),
    }))
}

/// The first part of [`prepare_side_worktree`], which needs no app handle:
/// create the side worktree at the branch's tip and record that commit on
/// the row as the session's base.
///
/// `None` means the row stopped being this start's while git worked, so
/// the start does not go on. What becomes of the worktree then depends on
/// the row:
///
/// - Deleted: the worktree is removed. The delete found nothing to remove.
/// - Ended, and still carrying this start's marker: a Stop took it. The
///   worktree is whole and belongs to the session, so its base is recorded
///   all the same, on the row at rest. Without it the row would say for
///   good that its worktree was still being prepared, and every Resume
///   would be refused over a worktree that is ready
///   ([`missing_side_worktree_refusal`]).
/// - Anything else is another turn's row by now, and is left alone.
pub(super) async fn make_side_worktree(
    store: &Arc<Store>,
    branch: &store::Branch,
    session_id: &str,
    start_agent_id: &str,
) -> Result<Option<crate::branches::IndependentWorktree>, String> {
    let main_worktree = store
        .get_workdir_for_branch(&branch.id)
        .map_err(|e| e.to_string())?
        .map(|workdir| PathBuf::from(workdir.path))
        .ok_or_else(|| format!("No worktree for branch: {}", branch.id))?;
    let side_worktree = git::independent_worktree_path_for(&branch.project_id, session_id)
        .map_err(|e| e.to_string())?;

    let created = {
        let main_worktree = main_worktree.clone();
        let side_worktree = side_worktree.clone();
        tauri::async_runtime::spawn_blocking(move || {
            crate::branches::create_independent_worktree(&main_worktree, &side_worktree)
        })
        .await
        .map_err(|e| format!("Worktree creation task failed: {e}"))??
    };

    if !branch_session_start_still_owned(store, session_id, start_agent_id)? {
        log::info!(
            "Session {session_id} was stopped, resumed, or deleted while its worktree was \
             created; not starting an agent"
        );
        match store.get_session(session_id).map_err(|e| e.to_string())? {
            None => {
                let removed = tauri::async_runtime::spawn_blocking(move || {
                    crate::branches::remove_independent_worktree(&main_worktree, &side_worktree)
                })
                .await;
                if !matches!(removed, Ok(Ok(()))) {
                    log::warn!(
                        "Could not remove the worktree of deleted session {session_id}: \
                         {removed:?}"
                    );
                }
            }
            Some(row) if row.agent_id.as_deref() == Some(start_agent_id) => {
                // Only while the row is still implementing, and it is not
                // an error when it is not: the start is over either way.
                match store.set_session_independent_base_sha(session_id, &created.base_sha) {
                    Ok(true) => log::info!(
                        "Session {session_id} was stopped while its worktree was created; \
                         the worktree is ready for a Resume"
                    ),
                    Ok(false) => {}
                    Err(e) => {
                        log::warn!("Could not record the base of stopped session {session_id}: {e}")
                    }
                }
            }
            Some(_) => {}
        }
        return Ok(None);
    }

    // The start of the range the session lands later. Recorded before the
    // agent can commit, and only while the row is still implementing.
    if !store
        .set_session_independent_base_sha(session_id, &created.base_sha)
        .map_err(|e| e.to_string())?
    {
        return Err(format!(
            "Session {session_id} is no longer an independent session that is implementing"
        ));
    }

    Ok(Some(created))
}

/// Start a queued independent session's implementation: claim the row, and
/// hand it to the second phase an immediate start runs behind its insert.
///
/// Everything slow happens in that second phase, on a task of its own that
/// holds the row's liveness (see the module doc). Before the claim there
/// are only store reads, and between the claim and the spawn nothing
/// awaits, which is the claim's invariant (see `QueuedSessionClaim::claim`):
/// this may be running on a request future, for "Start now", and a caller
/// dropped there would leave a `running` row nobody finishes.
///
/// The claimed row is given the temporary startup marker an immediate
/// start inserts its row with, so the second phase can tell its row from a
/// turn a Stop and Resume put in its place.
pub(super) async fn start_queued_implementation(
    store: Arc<Store>,
    registry: Arc<session_runner::SessionRegistry>,
    app_handle: tauri::AppHandle,
    branch_id: String,
    session: store::Session,
    provider: Option<String>,
    claim: QueuedSessionClaim,
) -> Result<QueuedSessionStart, String> {
    let session_id = session.id.clone();
    let (prompt, launch_context) = extract_launch_context(&session.prompt)?;
    let target = resolve_branch_session_target(&store, &branch_id)?;
    if let Some(refusal) = independent_mode_refusal(&target.branch) {
        return Err(refusal.to_string());
    }
    let artifact_id = store
        .get_commit_by_session(&session_id)
        .map_err(|e| e.to_string())?
        .map(|commit| commit.id)
        .ok_or_else(|| format!("Queued session {session_id} has no pending commit"))?;
    let image_ids = store
        .get_image_ids_for_session(&session_id)
        .unwrap_or_default();
    let provider = session.provider.clone().or(provider);
    let start_agent_id = new_pending_branch_start_agent_id();

    // Live from before the claim flips the row to `running` until the
    // second phase has handed it to the runner or ended it: the hold moves
    // into that task with the row.
    let liveness = registry.hold(&session_id);

    let claimed = claim.claim(&store)?;
    if claimed != QueuedSessionStart::Started {
        return Ok(claimed);
    }

    // The row is ours and `running` from here.
    let marked = (|| -> Result<(), String> {
        if !store
            .mark_claimed_session_start(&session_id, session.agent_id.as_deref(), &start_agent_id)
            .map_err(|e| e.to_string())?
        {
            return Err(format!(
                "Queued session {session_id} changed as its start was claimed"
            ));
        }
        store
            .mark_session_artifact_started(&session_id)
            .map_err(|e| e.to_string())
    })();
    if let Err(error) = marked {
        return Err(fail_claimed_queued_start(
            &store,
            &app_handle,
            &branch_id,
            &target.branch.project_id,
            &session_id,
            error,
        ));
    }

    session_runner::emit_session_running(
        &app_handle,
        &session_id,
        &branch_id,
        &target.branch.project_id,
        BranchSessionType::Commit.as_str(),
    );

    tauri::async_runtime::spawn(complete_running_branch_session_start(
        store,
        registry,
        app_handle,
        target,
        CreatedBranchSession {
            session,
            artifact_id,
            start_agent_id,
            _liveness: liveness,
        },
        prompt,
        BranchSessionType::Commit,
        provider,
        image_ids,
        launch_context,
        CommitMode::Independent,
    ));

    Ok(QueuedSessionStart::Started)
}

#[cfg(test)]
mod early_end_tests;
#[cfg(test)]
mod tests;
