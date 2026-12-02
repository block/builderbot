//! Continuing an independent commit session after its commits have landed.
//!
//! A landed session ([`store::IndependentPhase::Integrated`]) has no side
//! worktree any more: it gave it up when it landed. A Continue, a Resume or
//! a queued follow-up therefore does not resume it where it stopped. The
//! session goes round its life again: its worktree is made again at the
//! same path, at the branch's tip as it is now, the same conversation is
//! loaded there, and what the new turn commits is landed through the
//! branch's queue like the first round's.
//!
//! The steps, and what each one is ordered against:
//!
//! 1. **The claim** (`continue_resume_gate`), under the branch's launch
//!    lock. The restarted session implements, so it is asked for a parallel
//!    slot, not for the branch's worktree, and is held to the same cap as a
//!    new independent start. A continue the user asked for on the session
//!    itself (`direct_restart_gate`) is held to that cap alone; any other
//!    also waits behind an implementation that is still queued. The claim
//!    writes `running` and the implementing phase in one statement, with
//!    the base cleared (`Store::claim_independent_session_restart`).
//! 2. **The worktree** ([`recreate_side_worktree`]), after the claim. The
//!    rule that removes side worktrees reads the phase off the row, under
//!    the clone's lock, and the run that landed the session may still be
//!    about to apply it: with the phase written first, that removal, and
//!    the sweep at launch, find a row that keeps its worktree.
//! 3. **The base**, as the last thing before the agent
//!    (`Store::finish_independent_session_restart`). Until it is written
//!    the row reads "running, implementing, no base", which is what the app
//!    shows as "Preparing worktree", what no resume in place accepts
//!    (`independent::missing_side_worktree_refusal`), and what the write
//!    itself compares, so it doubles as the check that the restart still
//!    owns its row.
//! 4. **The turn**, an ordinary resume in the side worktree whose prompt
//!    starts with [`restart_prompt`]. Its end is the runner's
//!    (`session_runner::independent`), as for any implementation turn.
//!
//! Everything slow happens on a task of its own ([`spawn_restart`]) that
//! holds the row's liveness, as an immediate branch start's second phase
//! does: making the worktree is a checkout plus the branch's prerun
//! actions, and the caller is a Tauri command or an MCP tool call.
//!
//! A restart that does not reach its agent is taken back ([`give_up`]): the
//! session returns to the integrated phase, what was made of the worktree
//! is removed, and a later Continue starts over. One a crash or a quit cut
//! off has nobody to take it back; the launch does it
//! ([`abandon_interrupted_restarts`]).
//!
//! The session's commit is recorded as a serial session's follow-up commit
//! is. The session has one `commits` row, which already carries the SHA of
//! its first landing. The second landing re-points that row at the
//! branch's new `HEAD` (`detect_session_commit`), and the earlier commit
//! stays on the timeline as the git commit it is.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::independent::independent_mode_refusal;
use super::integration::carries_a_message;
use super::{
    fail_session_start_on_error, launch_resume, prepare_resume, ClaimedResume, ResumePlan,
};
use crate::actions::{ActionExecutor, ActionRegistry};
use crate::branches::{independent_cleanup, IndependentWorktree};
use crate::git;
use crate::session_runner;
use crate::store::{self, IndependentPhase, SessionStatus, Store};

/// The restart prompt's first sentence, the same for every session.
///
/// The app keeps prompts Staged writes out of a session's subtitle by
/// matching their text, and the rest of this one names the session's
/// worktree and base and ends with what the user wrote, so it is
/// recognised by how it starts: this sentence is repeated in
/// `stagedResumePrompts.ts` (`STAGED_RESUME_PROMPT_PREFIXES`), and
/// `stagedResumePrompts.test.ts` reads this file to check the two agree.
/// Keep the `…RESUME_PROMPT` name for that test to find it.
pub(super) const RESTART_RESUME_PROMPT: &str =
    "Your commits have landed on the branch, and this session is being continued.";

/// What a restart reports when its row was stopped or deleted while its
/// worktree was made.
pub(super) const RESTART_STOPPED_ERROR: &str =
    "Session was stopped before it could be continued in a new worktree";

/// Why a landed session is not resumed where it stopped, for a resume
/// that reached `prepare_resume` without restarting it.
pub(super) const RESUME_IN_PLACE_REFUSAL: &str =
    "the session's commits have landed on the branch and its worktree was removed; continuing \
     it starts in a new worktree";

/// Whether continuing `session` starts its implementation over: its
/// commits have landed, so there is no side worktree to resume it in.
pub(super) fn restarts_implementation(session: &store::Session) -> bool {
    session.independent_phase == Some(IndependentPhase::Integrated)
}

/// Where a restart makes the session's side worktree, and from what.
#[derive(Debug, Clone)]
pub(super) struct RestartTarget {
    pub(super) branch: store::Branch,
    /// The branch's own worktree, whose tip the side worktree starts at.
    pub(super) main_worktree: PathBuf,
    /// The side worktree's root: the path the session's first one had.
    pub(super) side_worktree: PathBuf,
}

/// Where the side worktree of `session` is made again, or why it cannot
/// be. The sentence is for the user or the calling agent.
///
/// The path is the one on the session's row, because the agent's
/// conversation is loaded in the directory it was started in. It has to be
/// the path a new session of this branch would get as well: the cleanup at
/// a branch's teardown, and the sweep at launch, look for a session's
/// worktree under its branch's project. A branch that was moved to another
/// project after the session landed fails that, and the session is not
/// continued.
pub(super) fn restart_target(
    store: &Store,
    session: &store::Session,
) -> Result<Result<RestartTarget, String>, String> {
    let refused = |why: &str| Ok(Err(format!("{why}; start a new session instead")));
    let Some(branch_id) = session.branch_id.as_deref() else {
        return refused("the session is not on a branch");
    };
    let Some(branch) = store.get_branch(branch_id).map_err(|e| e.to_string())? else {
        return refused("the session's branch is gone");
    };
    if independent_mode_refusal(&branch).is_some() {
        return refused("the session's branch is now a remote branch");
    }
    let Some(main_worktree) = store
        .get_workdir_for_branch(&branch.id)
        .map_err(|e| e.to_string())?
        .map(|workdir| PathBuf::from(workdir.path))
        .filter(|path| path.is_dir())
    else {
        return refused("the session's branch has no worktree");
    };
    // The commit the session landed as: what a restart that does not start
    // is recognised by (`Store::abandon_independent_session_restart`).
    let landed = store
        .get_commit_by_session(&session.id)
        .map_err(|e| e.to_string())?
        .is_some_and(|commit| commit.branch_id == branch.id && commit.sha.is_some());
    if !landed {
        return refused("the commit the session landed is no longer on its branch's timeline");
    }
    let side_worktree = git::independent_worktree_path_for(&branch.project_id, &session.id)
        .map_err(|e| e.to_string())?;
    let recorded =
        git::independent_worktree_containing(Path::new(&session.working_dir), &session.id);
    if recorded != Some(side_worktree.as_path()) {
        return refused(
            "the session's branch has moved to another project since its commits landed",
        );
    }
    Ok(Ok(RestartTarget {
        branch,
        main_worktree,
        side_worktree,
    }))
}

/// Whether the row of `session_id` is still the one a restart claimed and
/// has not finished: `running` under this process, implementing, with no
/// base yet.
///
/// Nothing else leaves a landed session's row like that. A Stop writes
/// `cancelled`, and no resume takes an implementing row that has no base,
/// so a row that was stopped stays stopped until the restart gives it up.
pub(super) fn restart_still_owned(store: &Store, session_id: &str) -> Result<bool, String> {
    let session = store.get_session(session_id).map_err(|e| e.to_string())?;
    Ok(session.is_some_and(|session| {
        session.status == SessionStatus::Running
            && session.owner_pid == Some(std::process::id())
            && session.independent_phase == Some(IndependentPhase::Implementing)
            && session.independent_base_sha.is_none()
    }))
}

/// Make the side worktree of a restarted session again, at the tip of the
/// branch's own worktree. Blocking: a checkout, under the clone's lock.
///
/// Called with the row already claimed (see the module doc for why the
/// phase is written first). Whatever is at the path is replaced: the
/// worktree the session landed from, if the run that landed it has not
/// removed it yet, holds nothing that is not on the branch.
///
/// A snapshot still pinned for the session goes first. It is from before
/// the landing, and the session is about to go round again: its next
/// integration would find it, take it for an attempt of its own that was
/// never restored, and put the branch back to before the session's first
/// landing. A snapshot that cannot be dropped fails the restart.
///
/// `None` means the row stopped being this restart's while git worked, so
/// there is nothing to start; the caller gives the restart up.
pub(super) fn recreate_side_worktree(
    store: &Store,
    session_id: &str,
    target: &RestartTarget,
) -> Result<Option<IndependentWorktree>, String> {
    drop_snapshot_of_landing(&target.main_worktree, session_id)?;
    let created =
        crate::branches::create_independent_worktree(&target.main_worktree, &target.side_worktree)?;
    if !restart_still_owned(store, session_id)? {
        log::info!(
            "Session {session_id} was stopped or deleted while its worktree was made again; \
             not starting an agent"
        );
        return Ok(None);
    }
    Ok(Some(created))
}

/// Drop the integration snapshot a landed session still has pinned.
fn drop_snapshot_of_landing(main_worktree: &Path, session_id: &str) -> Result<(), String> {
    let pinned = crate::git::pinned_integration_snapshot(main_worktree, session_id);
    if matches!(pinned, Ok(None)) {
        return Ok(());
    }
    log::warn!(
        "Session {session_id}: its landing left an integration snapshot pinned ({pinned:?}); \
         dropping it before the session starts over"
    );
    crate::git::discard_integration_snapshot(main_worktree, session_id).map_err(|e| {
        format!(
            "The snapshot the session's earlier integration left in the clone could not be \
             removed: {e}"
        )
    })
}

/// Take back a restart that did not reach its agent: the session returns
/// to the integrated phase, and what was made of its side worktree is
/// removed. Blocking: the removal deletes a checkout.
///
/// For a row that is no longer `running`: one the restart's failure ended,
/// one a Stop ended, or one that was deleted. The phase goes back first,
/// so the removal, which asks the row under the clone's lock, finds a
/// session that has landed (or none) and a later Continue's claim, which
/// needs that phase, comes after it.
///
/// Returns whether the row went back to integrated. `false` is a row that
/// is gone, or one this restart had already handed on.
pub(super) fn give_up(store: &Store, session_id: &str, side_worktree: &Path) -> bool {
    let abandoned = match store.abandon_independent_session_restart(session_id) {
        Ok(abandoned) => abandoned,
        Err(e) => {
            log::warn!("Session {session_id}: could not take its restart back: {e}");
            false
        }
    };
    if abandoned {
        log::info!(
            "Session {session_id}: its restart did not start an agent; it is a landed session \
             again"
        );
    }
    independent_cleanup::apply_lifetime_rule(store, side_worktree, session_id, &[]);
    abandoned
}

/// At launch: take back the restarts a crash or a quit cut off while their
/// worktrees were made. Their rows are no longer `running` (the dead-owner
/// recovery or the quit ended them), and no run is left to give them up.
///
/// Only the rows are put back. The directories are the launch sweep's
/// (`independent_cleanup::sweep_orphaned_side_worktrees`), which runs after
/// this and removes what a landed session's row does not keep.
pub(crate) fn abandon_interrupted_restarts(store: &Store) {
    match store.abandon_interrupted_independent_session_restarts() {
        Ok(sessions) if sessions.is_empty() => {}
        Ok(sessions) => log::info!(
            "Put {} independent session(s) back as landed: their restart was cut off before \
             its worktree was ready ({})",
            sessions.len(),
            sessions.join(", ")
        ),
        Err(e) => log::warn!("Could not take back interrupted session restarts: {e}"),
    }
}

/// The prompt of a restarted session's first turn: where the agent is now,
/// the rules of an implementation, and then what the user sent.
///
/// The conversation was last told, when it was asked to land its commits,
/// that its own worktree no longer matched the branch. This says that it
/// does again, and repeats what the first round's prompt said about
/// working there (`independent::implementation_guidance`), which the
/// request to land has since contradicted: that one had the agent write in
/// the branch's worktree.
///
/// A message that is only the Resume button's adds nothing to say, so the
/// prompt ends by asking the agent to carry on.
pub(super) fn restart_prompt(working_dir: &Path, base_sha: &str, message: &str) -> String {
    let working_dir = working_dir.display();
    let mut prompt = format!(
        "{RESTART_RESUME_PROMPT} Your private worktree was removed when they landed and has \
         been created again for this turn, at the same path, from the branch as it is now.\n\
         \n\
         Your worktree (working directory):  {working_dir}\n\
         Base, the branch tip it starts at:  {base_sha}\n\
         \n\
         It is on a detached HEAD at that commit, which contains your earlier commits as they \
         landed and whatever else has landed on the branch since. Anything you left in the old \
         worktree that was not committed is gone, and so is what was installed or built there. \
         The branch itself is checked out in a different worktree, and other sessions may change \
         it while you work; you will not see their changes here.\n\
         - Work here again, not in the branch worktree. The access you were given to it to land \
         your commits has ended.\n\
         - Commit everything that is meant to land and leave this worktree clean when you \
         finish. More than one commit is fine. Make new commits; do not amend or rewrite the \
         ones that have landed.\n\
         - Do not create, switch or delete branches, do not push, and do not write to any \
         other worktree.\n\
         \n\
         If you commit anything, Staged will ask you later, in this conversation, to apply the \
         new commits to the branch, as it did before. If this turn needs no change to the \
         code, commit nothing.\n"
    );
    let message = message.trim();
    if !carries_a_message(message, &[]) {
        prompt.push_str("\nContinue the work from here.\n");
    } else {
        prompt.push_str("\nThe user sent this to continue the session:\n\n");
        prompt.push_str(message);
        prompt.push('\n');
    }
    prompt
}

/// What the first turn of a restarted session is sent with.
pub(super) struct RestartMessage {
    pub(super) prompt: String,
    pub(super) image_ids: Vec<String>,
    /// The queued follow-up `prompt` came from, already claimed for
    /// sending. It goes back on the session's queue if no turn starts.
    pub(super) queued_message_id: Option<String>,
    /// The branch a caller named for the resume, as `prepare_resume`
    /// takes it.
    pub(super) branch_id: Option<String>,
    pub(super) acp_config_selection: Option<store::AcpConfigSelection>,
}

/// Go on with a restart `continue_resume_gate` claimed, behind the
/// caller's answer: announce the row as running, and leave the worktree,
/// the base and the agent to a task of its own ([`run_restart`]).
///
/// The claim moves into that task with its liveness hold, so the row stays
/// live for the stranded-session sweep until the runner has registered it
/// or the task has ended it.
pub(super) fn spawn_restart(
    store: Arc<Store>,
    registry: Arc<session_runner::SessionRegistry>,
    action_executor: Arc<ActionExecutor>,
    action_registry: Arc<ActionRegistry>,
    app_handle: tauri::AppHandle,
    claim: ClaimedResume,
    message: RestartMessage,
) {
    let session_id = claim.session.id.clone();
    let branch_id = store.get_branch_id_for_session(&session_id).ok().flatten();
    let project_id = store.get_project_id_for_session(&session_id).ok().flatten();
    if let (Some(branch_id), Some(project_id)) = (branch_id.as_deref(), project_id.as_deref()) {
        session_runner::emit_session_running(
            &app_handle,
            &session_id,
            branch_id,
            project_id,
            super::BranchSessionType::Commit.as_str(),
        );
    }
    tauri::async_runtime::spawn(run_restart(
        store,
        registry,
        action_executor,
        action_registry,
        app_handle,
        claim,
        message,
        branch_id,
        project_id,
    ));
}

/// How a restart's preparation left it.
enum Prepared {
    /// The worktree is there and the resume is planned: all that is left
    /// is the base and the launch, which nothing waits between.
    Ready {
        plan: Box<ResumePlan>,
        /// The row as it reads once the base is written.
        session: Box<store::Session>,
        base_sha: String,
    },
    /// The row was stopped or deleted on the way.
    Stopped,
}

/// The second phase of a restart: make the worktree, run the branch's
/// prerun actions in it, plan the resume, then record the base and hand
/// the row to the runner.
///
/// Nothing here returns to a caller. A failure is recorded on the row,
/// which then goes back to being a landed session ([`give_up`]); so does a
/// row a Stop ended on the way. Either way the message is kept: a queued
/// follow-up goes back on the session's queue, and one the user typed is
/// queued, so that the Continue it was sent with can be made again.
#[allow(clippy::too_many_arguments)]
async fn run_restart(
    store: Arc<Store>,
    registry: Arc<session_runner::SessionRegistry>,
    action_executor: Arc<ActionExecutor>,
    action_registry: Arc<ActionRegistry>,
    app_handle: tauri::AppHandle,
    claim: ClaimedResume,
    message: RestartMessage,
    branch_id: Option<String>,
    project_id: Option<String>,
) {
    let ClaimedResume { session, _liveness } = claim;
    let session_id = session.id.clone();

    let prepared = prepare_restart(&store, &app_handle, &session, &message).await;

    // From here to the launch nothing awaits: the base write is the check
    // that the row is still this restart's, and a Stop between it and the
    // runner's registration would otherwise be lost (see
    // `QueuedSessionClaim::claim`).
    let outcome: Result<(), String> = match prepared {
        Ok(Prepared::Ready {
            plan,
            session: resumed,
            base_sha,
        }) => match store.finish_independent_session_restart(&session_id, &base_sha) {
            Ok(true) => {
                let prompt = restart_prompt(&plan.working_dir, &base_sha, &message.prompt);
                // A failure in here is recorded on the row by the launch.
                // The base is written, so what is left is an implementing
                // session that stopped, with its worktree.
                if let Err(e) = launch_resume(
                    *plan,
                    Arc::clone(&store),
                    Arc::clone(&registry),
                    action_executor,
                    action_registry,
                    app_handle.clone(),
                    &resumed,
                    prompt,
                    Some(message.image_ids.clone()),
                    message.queued_message_id.clone(),
                ) {
                    log::error!("Session {session_id}: its restarted turn did not start: {e}");
                    keep_message(&store, &session, &message, &e);
                }
                return;
            }
            Ok(false) => Err(RESTART_STOPPED_ERROR.to_string()),
            Err(e) => Err(e.to_string()),
        },
        Ok(Prepared::Stopped) => Err(RESTART_STOPPED_ERROR.to_string()),
        Err(e) => Err(e),
    };
    let Err(error) = outcome else { return };

    // Ends the row if it is still `running` (a failure), and drains the
    // branch; a row a Stop or a delete already ended is left as it is.
    let drained = store
        .get_session(&session_id)
        .ok()
        .flatten()
        .is_some_and(|row| row.status == SessionStatus::Running);
    let _ = fail_session_start_on_error(
        &store,
        &registry,
        &app_handle,
        &session_id,
        branch_id.clone(),
        project_id,
        Err::<(), String>(error.clone()),
    );
    keep_message(&store, &session, &message, &error);

    let side_worktree =
        git::independent_worktree_containing(Path::new(&session.working_dir), &session_id)
            .map(Path::to_path_buf);
    if let Some(side_worktree) = side_worktree {
        let store = Arc::clone(&store);
        let session_id = session_id.clone();
        let gave_up = tauri::async_runtime::spawn_blocking(move || {
            give_up(&store, &session_id, &side_worktree)
        })
        .await;
        if let Err(e) = gave_up {
            log::warn!("The cleanup of a restart that did not start failed: {e}");
        }
    }

    // A Stop in this window found no runner and wrote `cancelled` itself,
    // which drains nothing (see `SecondPhaseOutcome::AlreadyEnded`), and
    // the restart held a parallel slot a queued implementation may want.
    if !drained {
        if let Some(branch_id) = branch_id.as_deref() {
            crate::session_queue::kick(
                &app_handle,
                branch_id,
                crate::session_queue::KickSource::StartFailed,
            );
        }
    }
}

/// Everything a restart waits for: the worktree, the branch's prerun
/// actions in it, and the resume's own preparation.
async fn prepare_restart(
    store: &Arc<Store>,
    app_handle: &tauri::AppHandle,
    session: &store::Session,
    message: &RestartMessage,
) -> Result<Prepared, String> {
    let session_id = session.id.as_str();
    let target = restart_target(store, session)??;

    let created = {
        let store = Arc::clone(store);
        let session_id = session_id.to_string();
        let target = target.clone();
        tauri::async_runtime::spawn_blocking(move || {
            recreate_side_worktree(&store, &session_id, &target)
        })
        .await
        .map_err(|e| format!("Worktree creation task failed: {e}"))??
    };
    let Some(created) = created else {
        return Ok(Prepared::Stopped);
    };

    // A fresh checkout has no installed dependencies. A failure here is the
    // agent's to work around, as it is for a new session's worktree.
    let still_wanted = || restart_still_owned(store, session_id).unwrap_or(false);
    match crate::branches::run_prerun_actions_in_independent_worktree(
        store,
        app_handle,
        &target.branch.id,
        &created.path,
        session.provider.as_deref(),
        &still_wanted,
    )
    .await
    {
        Ok(count) => {
            log::info!("Session {session_id}: ran {count} prerun actions in its new worktree")
        }
        Err(e) => {
            log::warn!("Session {session_id}: prerun actions in its new worktree failed: {e}")
        }
    }

    // The row as the resume will find it: the claim's, with the base the
    // worktree was made at. The base is not on the row yet (it is written
    // last, see the module doc), and `prepare_resume` refuses an
    // implementing session without one, so it is planned from this.
    let Some(mut resumed) = store.get_session(session_id).map_err(|e| e.to_string())? else {
        return Ok(Prepared::Stopped);
    };
    if !restart_still_owned(store, session_id)? {
        return Ok(Prepared::Stopped);
    }
    resumed.independent_base_sha = Some(created.base_sha.clone());
    let plan = prepare_resume(
        store,
        &resumed,
        message.branch_id.clone(),
        message.acp_config_selection.clone(),
    )
    .await?;

    Ok(Prepared::Ready {
        plan: Box::new(plan),
        session: Box::new(resumed),
        base_sha: created.base_sha,
    })
}

/// Keep the message of a restart that started no turn where the user can
/// send it again: a queued follow-up goes back on the session's queue with
/// the reason, and one that was typed is queued. A message that is only
/// the Resume button's is not kept: pressing it again says the same.
fn keep_message(store: &Store, session: &store::Session, message: &RestartMessage, why: &str) {
    let kept = match message.queued_message_id.as_deref() {
        Some(id) => store
            .release_queued_session_message(id, Some(why))
            .map(|_| ()),
        None if carries_a_message(&message.prompt, &message.image_ids) => store
            .add_queued_session_message(
                &session.id,
                &message.prompt,
                &message.image_ids,
                session.branch_id.as_deref(),
            )
            .map(|_| ()),
        None => Ok(()),
    };
    if let Err(e) = kept {
        log::warn!(
            "Session {}: could not keep the message its restart was sent with: {e}",
            session.id
        );
    }
}

#[cfg(test)]
mod tests;
