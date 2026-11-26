//! Putting the branch's worktree back for an integration that has no run
//! left to settle it.
//!
//! A turn that ends while Staged is running is settled by its run
//! (`settle`), a quit included: the quit stops the agent and waits for the
//! run to end. What is left for here is a run that never got to settle:
//!
//! - **Its process is gone.** A crash, or a kill, leaves the row `running`
//!   in the integrating phase with a dead owner. The dead-owner recovery
//!   ends such a row, and calls [`restore_before_ending`] first, while the
//!   row still holds its branch's exclusive slot.
//!   A quit whose budget the run outlasts leaves the row like that too:
//!   its sweep does not end a `running` integration, so the row goes on
//!   holding the branch until the next launch finds its owner dead.
//! - **A quit ended the row.** A run that settled inside the quit's budget
//!   wrote its own end, as `app_quit`, usually with nothing left pinned.
//!   [`recover_interrupted_integrations`] finds those rows at the next
//!   launch, and restores what one of them still has pinned.
//!
//! Either way the snapshot the turn pinned is still in the clone, and it
//! holds all that a restore needs: the tip, the uncommitted changes, and
//! the list of the files that were untracked (see
//! [`git::restore_worktree_to_snapshot`]). An integration whose turn was
//! not seen to end is never recorded, whatever it left on the branch: the
//! session goes back to the phase that waits for the branch, and lands
//! from the branch's tip when its turn on the queue comes again.
//!
//! What the two differ in is what they know about the branch since the
//! snapshot ([`SinceSnapshot`]). A dead owner's row is still `running`, so
//! nothing else has been started in the branch's worktree and what is on
//! the branch past the snapshot's tip is the turn's: the restore resets
//! it. The launch pass's rows are not `running` and have not held the
//! worktree, so other sessions may have landed since: the restore resets
//! only a branch that is still where the attempt left it, and otherwise
//! leaves everything as it is. Where another session is at work in the
//! worktree right now, the restore is left to the session's next attempt.
//! So it is where the worktree has uncommitted changes that are not the
//! snapshot's: a reset would have to set them aside, and this pass has no
//! row to say on where they went. The next attempt has.
//!
//! A row a Stop or a failure left in the integrating phase is not touched
//! here. Its run settled it, and if that restore could not be done, its
//! Retry, which the user asks for, is what looks again
//! (`preflight::restore_earlier_attempt`).

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use super::settle::short;
use crate::git::{self, HeadLeftAlone, RestoreOutcome, SinceSnapshot};
use crate::store::{IndependentPhase, Session, SessionStatus, Store};

/// One recovery at a time in this process: the launch pass and the
/// dead-owner sweep's first round can come at once, and two restores of
/// one worktree would trip over each other's index lock.
static RECOVERING: Mutex<()> = Mutex::new(());

fn recovering() -> MutexGuard<'static, ()> {
    RECOVERING.lock().unwrap_or_else(|p| p.into_inner())
}

/// What became of the branch's worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Recovered {
    /// No snapshot was pinned: the turn never changed the worktree, or its
    /// run put it back before it went.
    NothingOwed,
    /// The worktree is back at the tip the turn started from, with the
    /// uncommitted changes it had then.
    Restored,
    /// Another session is at work in the branch's worktree, or uncommitted
    /// work is there that a reset would have to set aside, so the restore
    /// is left to this session's next attempt, which runs it while it
    /// holds the worktree and has a row to report on
    /// (`preflight::restore_earlier_attempt`).
    LeftToNextAttempt,
    /// The restore could not be done, or stopped at a `HEAD` that is not
    /// the turn's doing. The snapshot stays pinned, and the text says what
    /// is wrong, for the session's row.
    NeedsAttention(String),
}

impl Recovered {
    /// The text for the session's row, when someone has to look.
    pub(crate) fn attention(&self) -> Option<&str> {
        match self {
            Self::NeedsAttention(text) => Some(text),
            Self::NothingOwed | Self::Restored | Self::LeftToNextAttempt => None,
        }
    }
}

/// Held from before the restore of a dead owner's integration until its
/// row has been ended and put back in the waiting phase.
pub(crate) struct DeadOwnerIntegration {
    pub(crate) recovered: Recovered,
    _recovering: MutexGuard<'static, ()>,
}

/// For the dead-owner recovery, before it ends `session`: if the row is an
/// integration, put the branch's worktree back.
///
/// `session` is the recovery's snapshot of a `running` row whose owner is
/// gone. The row is read again here: it has to be that same run still,
/// since a row that was recovered, re-queued and claimed in between is a
/// live integration in the same worktree.
///
/// The row is `running` throughout, so nothing else is started in the
/// branch's worktree. Returns `None` for a session that is not one.
pub(crate) fn restore_before_ending(
    store: &Store,
    session: &Session,
) -> Option<DeadOwnerIntegration> {
    if session.independent_phase != Some(IndependentPhase::Integrating) {
        return None;
    }
    let guard = recovering();
    let row = store.get_session(&session.id).ok().flatten()?;
    let same_run = row.status == SessionStatus::Running
        && row.independent_phase == Some(IndependentPhase::Integrating)
        && row.owner_pid == session.owner_pid;
    if !same_run {
        return None;
    }
    log::info!(
        "Session {}: its integration's owner process {:?} is gone",
        session.id,
        session.owner_pid
    );
    // The row has been `running` since the snapshot was taken, and still
    // is: the branch's worktree was this integration's throughout.
    Some(DeadOwnerIntegration {
        recovered: restore_branch_worktree(store, &row, SinceSnapshot::Held),
        _recovering: guard,
    })
}

/// Put a session whose integration was interrupted back in the phase that
/// waits for the branch, once its row has been ended.
pub(crate) fn wait_for_branch_again(store: &Store, session_id: &str) {
    match store.return_independent_session_to_awaiting_integration(session_id) {
        Ok(true) => {}
        Ok(false) => log::debug!(
            "Session {session_id}: left the integrating phase before its recovery could move it"
        ),
        Err(e) => log::warn!(
            "Session {session_id}: could not put its interrupted integration back in the \
             waiting phase: {e}"
        ),
    }
}

/// Restore the branch worktrees of the integrations a quit left unsettled,
/// and put their sessions back in the phase that waits for the branch.
/// Returns the sessions it moved.
///
/// Run once at launch, after the dead-owner recovery and before anything
/// kicks a branch's queue or resumes a session: until this returns, a
/// branch's worktree may still be in the middle of a cherry-pick.
///
/// The rows are the ones in the integrating phase that an app quit ended,
/// and any that are `queued` there, which nothing writes and nothing could
/// start. A row found here usually has nothing pinned, because its run
/// settled before the quit finished; it is moved to the waiting phase all
/// the same, which is where the launch resume and the queue look for it.
pub(crate) fn recover_interrupted_integrations(store: &Store) -> Vec<String> {
    let sessions = match store.get_independent_sessions_interrupted_integrating() {
        Ok(sessions) => sessions,
        Err(e) => {
            log::warn!("Could not list the integrations a quit interrupted: {e}");
            return Vec::new();
        }
    };
    let _guard = recovering();
    let mut moved = Vec::new();
    for session in sessions {
        let recovered = if branch_worktree_in_use(store, &session) {
            Recovered::LeftToNextAttempt
        } else {
            // The row ended some time ago and gave the worktree up then.
            // Nobody asked for this pass, and it has no row text to say
            // what a reset set aside, so where there is uncommitted work
            // to set aside the restore is left to the next attempt too.
            restore_branch_worktree(store, &session, SinceSnapshot::ReleasedUnattended)
        };
        match store.return_independent_session_to_awaiting_integration(&session.id) {
            Ok(true) => {
                log::info!(
                    "Session {}: its integration was interrupted by a quit ({recovered:?}); it \
                     waits for the branch again",
                    session.id
                );
                moved.push(session.id);
            }
            Ok(false) => {}
            Err(e) => log::warn!(
                "Session {}: could not put its interrupted integration back in the waiting \
                 phase: {e}",
                session.id
            ),
        }
    }
    moved
}

/// Whether a session is at work in the branch's own worktree right now.
///
/// The rows of the launch pass are not `running`, so they do not hold the
/// worktree: another Staged instance may have started the branch's next
/// session there since the quit. A reset under that session would take its
/// work, so the worktree is left as it is. A store that cannot say counts
/// as in use.
fn branch_worktree_in_use(store: &Store, session: &Session) -> bool {
    session.branch_id.as_deref().is_some_and(|branch_id| {
        store
            .has_running_session_in_branch_worktree(branch_id)
            .unwrap_or(true)
    })
}

/// Run the restore the session's integration turn left owed, if it left
/// one, and say what that did. `since` is what the caller knows of the
/// branch's worktree since the turn's snapshot was taken.
fn restore_branch_worktree(store: &Store, session: &Session, since: SinceSnapshot) -> Recovered {
    let session_id = session.id.as_str();
    let Some((main_worktree, branch_name)) = branch_worktree(store, session) else {
        // The branch or its worktree is gone, and the snapshot went with
        // the teardown.
        return Recovered::NothingOwed;
    };
    let pinned = match git::pinned_integration_snapshot(&main_worktree, session_id) {
        Ok(Some(pinned)) => pinned,
        Ok(None) => return Recovered::NothingOwed,
        Err(e) => {
            return needs_attention(
                session_id,
                format!(
                    "The integration was interrupted, and the snapshot of the branch worktree \
                     taken before it could not be read: {e}."
                ),
            )
        }
    };
    let was_at = short(&pinned.tip).to_string();
    let kept_changes = match (
        pinned.changes.as_deref(),
        git::integration_snapshot_namespace(session_id),
    ) {
        (Some(_), Ok(namespace)) => {
            format!(" The uncommitted changes it had then are kept at {namespace}changes.")
        }
        _ => String::new(),
    };
    match git::restore_worktree_to_snapshot(&main_worktree, &branch_name, session_id, since) {
        Ok(RestoreOutcome::NothingPinned) => Recovered::NothingOwed,
        Ok(RestoreOutcome::Restored {
            head_before,
            aborted,
            set_aside,
            ..
        }) => {
            if let Some(set_aside) = set_aside {
                // Only from a caller that asked for it, and it has the
                // row to say so on. Logged here as well.
                log::warn!(
                    "Session {session_id}: the uncommitted changes that were in the branch \
                     worktree ({}) were set aside in the commit {}, kept at {}",
                    set_aside.paths.join(", "),
                    set_aside.kept.commit,
                    set_aside.kept.reference
                );
            }
            log::info!(
                "Session {session_id}: the integration was interrupted; put the branch worktree \
                 back to {was_at} (it was at {}{})",
                short(&head_before),
                aborted
                    .map(|operation| format!(", in the middle of a {}", operation.command()))
                    .unwrap_or_default()
            );
            Recovered::Restored
        }
        Ok(RestoreOutcome::HeadLeftAlone {
            why: HeadLeftAlone::UncommittedWorkSince { paths },
            ..
        }) => {
            log::warn!(
                "Session {session_id}: the integration was interrupted, and the branch \
                 worktree has uncommitted changes that are not from before it ({}); leaving \
                 the restore to the session's next attempt, which sets them aside and says so",
                paths.join(", ")
            );
            Recovered::LeftToNextAttempt
        }
        Ok(RestoreOutcome::HeadLeftAlone { head, why, .. }) => {
            let what = match why {
                HeadLeftAlone::NotOnBranch {
                    checked_out: Some(other),
                } => format!("the branch worktree is on {other}, not on {branch_name}"),
                HeadLeftAlone::NotOnBranch { checked_out: None } => {
                    format!("the branch worktree is on a detached HEAD, not on {branch_name}")
                }
                HeadLeftAlone::DoesNotDescendFromTip => format!(
                    "{branch_name} was moved to {} by something other than the integration",
                    short(&head)
                ),
                HeadLeftAlone::MovedSinceAttempt { last_seen_at } => format!(
                    "{branch_name} has moved to {} since the integration left it at {}",
                    short(&head),
                    short(&last_seen_at)
                ),
                // Taken by the arm above.
                HeadLeftAlone::UncommittedWorkSince { paths } => format!(
                    "the branch worktree has uncommitted changes made since ({})",
                    paths.join(", ")
                ),
            };
            needs_attention(
                session_id,
                format!(
                    "The integration was interrupted, and {what}, so Staged left it as it is \
                     and it needs attention. It was at {was_at} before the integration.\
                     {kept_changes}"
                ),
            )
        }
        Err(e) => needs_attention(
            session_id,
            format!(
                "The integration was interrupted, and the branch worktree could not be put \
                 back and needs attention: {e}. It was at {was_at} before the integration.\
                 {kept_changes} Retrying the integration tries the restore again."
            ),
        ),
    }
}

fn needs_attention(session_id: &str, text: String) -> Recovered {
    log::error!("Session {session_id}: {text}");
    Recovered::NeedsAttention(text)
}

/// The branch's own worktree and the branch it has checked out.
fn branch_worktree(store: &Store, session: &Session) -> Option<(PathBuf, String)> {
    let branch_id = session.branch_id.as_deref()?;
    let branch = store.get_branch(branch_id).ok().flatten()?;
    let workdir = store.get_workdir_for_branch(branch_id).ok().flatten()?;
    let main_worktree = PathBuf::from(workdir.path);
    main_worktree
        .is_dir()
        .then_some((main_worktree, branch.branch_name))
}

#[cfg(test)]
mod tests;
