//! The end of an integration turn: record what landed, or put the branch's
//! worktree back.

use std::path::{Path, PathBuf};

use crate::git::{
    self, HeadLeftAlone, IntegratedWorktree, RestoreOutcome, SinceSnapshot, WorktreeSnapshot,
};
use crate::store::{CompletionReason, IndependentPhase, SessionStatus, Store};

use super::super::late_stop::{self, TerminalDecision};

/// What a run that lands an independent commit session carries about the
/// branch's worktree, from before its turn to after it
/// ([`SessionConfig::integration`](super::super::SessionConfig::integration)).
///
/// It is also the run's whole claim to anything outside its working
/// directory. A run's agent is told about a second directory only from
/// here ([`Self::additional_directories`]); there is no other place on a
/// [`SessionConfig`](super::super::SessionConfig) to name one. The fields
/// are this module's, and the type cannot be cloned, so a run has a turn
/// only if [`super`] built that run: no other start, and no implementation
/// turn of the same session, can be given the branch's worktree.
#[derive(Debug)]
pub struct IntegrationTurn {
    /// The root of the branch's own worktree, where the turn's commits go.
    pub(super) main_worktree: PathBuf,
    /// The branch that worktree has checked out.
    pub(super) branch_name: String,
    /// The worktree's uncommitted state when the turn started. Its refs are
    /// pinned under the session's id until the turn is settled.
    pub(super) snapshot: WorktreeSnapshot,
    /// The git directory the clone's worktrees share. A commit in the
    /// branch's worktree is written here, not under the worktree's root.
    pub(super) git_dir: PathBuf,
}

impl IntegrationTurn {
    /// The directories outside the run's working directory (the session's
    /// side worktree) that its agent writes in, by absolute path: the
    /// branch's own worktree and the clone's git directory. The harness is
    /// told about them for this run only (see
    /// [`second_directory`](super::super::second_directory)).
    pub(in super::super) fn additional_directories(&self) -> Vec<PathBuf> {
        vec![self.main_worktree.clone(), self.git_dir.clone()]
    }

    /// A turn over a clean worktree, for the runner's tests of what it
    /// grants from one. They are outside this module, so they cannot build
    /// a turn any other way, and neither can anything that is not a test.
    #[cfg(test)]
    pub(in super::super) fn for_test(main_worktree: PathBuf, git_dir: PathBuf) -> Self {
        Self {
            main_worktree,
            branch_name: "feature".to_string(),
            snapshot: WorktreeSnapshot {
                tip: "1111111111111111111111111111111111111111".to_string(),
                tracked_paths: Vec::new(),
                untracked_paths: Vec::new(),
            },
            git_dir,
        }
    }
}

/// How an integration turn was settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) struct Settled {
    /// The decision the run records.
    pub(in super::super) decision: TerminalDecision,
    /// What someone has to look at in the branch's worktree, when settling
    /// could not leave it as it should be. It is in the decision's error
    /// already, and is kept here as well because a Stop that lands after
    /// this replaces the whole decision: see [`decision_after_late_stop`].
    pub(in super::super) attention: Option<String>,
}

/// Settle the integration turn of `session_id`, whose run decided
/// `decided`, and return the decision the run records.
///
/// Called while the row is still `running`, so the branch's exclusive slot
/// is held for whatever is done to the branch's worktree here.
///
/// - **A turn that completed** is checked
///   ([`git::validate_integrated_worktree`]). A worktree that passes is
///   recorded ([`record_landing`]): the snapshot is let go and the
///   session's phase moves to `integrated`. The decision stands, and the
///   run's hooks then link the branch's new `HEAD` to the session's commit.
///   One that does not pass is put back, and the decision becomes an error
///   that says why.
/// - **Any other end** (a Stop, an error, a pause for a provider limit or
///   the network) puts the worktree back and keeps the decision. A failed
///   turn's message gains what was done to the worktree.
///
/// The phase of a turn that did not land is left `integrating`, which is
/// what Retry looks for, except for a pause: see [`wait_again`].
pub(in super::super) fn settle_turn(
    turn: &IntegrationTurn,
    session_id: &str,
    store: &Store,
    decided: TerminalDecision,
) -> Settled {
    let (status, error, reason, recovery) = decided;
    if super::super::terminal_state_completed_successfully(status, &reason) {
        return match land(turn, session_id, store) {
            Landing::Landed => Settled {
                decision: (status, error, reason, recovery),
                attention: None,
            },
            Landing::Invalid(why) => {
                let restored = restore_main_worktree(turn, session_id);
                log::warn!("Session {session_id}: the integration did not land: {why}");
                Settled {
                    decision: (
                        SessionStatus::Error.as_str(),
                        Some(format!(
                            "The integration did not land: {why}. {}",
                            restored.text
                        )),
                        CompletionReason::TurnComplete,
                        None,
                    ),
                    attention: restored.attention(),
                }
            }
            Landing::RowEnded => {
                let restored = restore_main_worktree(turn, session_id);
                Settled {
                    decision: (
                        SessionStatus::Cancelled.as_str(),
                        restored.attention(),
                        CompletionReason::Interrupted,
                        None,
                    ),
                    attention: restored.attention(),
                }
            }
            Landing::Unrecorded(text) => {
                log::error!("Session {session_id}: {text}");
                Settled {
                    decision: (
                        SessionStatus::Error.as_str(),
                        Some(text.clone()),
                        CompletionReason::TurnComplete,
                        None,
                    ),
                    attention: Some(text),
                }
            }
        };
    }

    let restored = restore_main_worktree(turn, session_id);
    let error = if status == SessionStatus::Error.as_str() {
        Some(match error {
            Some(error) => format!("{error} {}", restored.text),
            None => restored.text.clone(),
        })
    } else {
        // A stopped or paused row says nothing of a worktree that is back
        // as it was. One that is not has to say so somewhere.
        match (error, restored.attention()) {
            (Some(error), Some(attention)) => Some(format!("{error} {attention}")),
            (error, attention) => error.or(attention),
        }
    };
    Settled {
        decision: (status, error, reason, recovery),
        attention: restored.attention(),
    }
}

/// The decision a run records after its hooks, given `late_stop`: the
/// reason of a Stop that landed after the run decided, if there was one
/// (see [`late_stop::terminal_decision_after_late_stop`]).
///
/// A late Stop replaces the whole decision, its error included. For an
/// integration that error may be the only place that says the branch's
/// worktree was left needing attention: settling comes before the hooks,
/// and a restore that waits out a locked index is just when a Stop is
/// pressed. The stopped row keeps that text. Without it the row would read
/// as a session that was simply stopped, over a worktree left in the
/// middle of an operation or on another branch.
pub(in super::super) fn decision_after_late_stop(
    decided: TerminalDecision,
    attention: Option<String>,
    late_stop: Option<CompletionReason>,
) -> TerminalDecision {
    let stopped_late = late_stop.is_some();
    let (status, error, reason, recovery) =
        late_stop::terminal_decision_after_late_stop(decided, late_stop);
    let error = if stopped_late {
        error.or(attention)
    } else {
        error
    };
    (status, error, reason, recovery)
}

/// Put a session whose integration turn was paused back in the phase that
/// waits for the branch, as its row is paused.
///
/// A paused row is not one of its branch's running sessions, so the next
/// queued session starts in the branch's worktree, which [`settle_turn`]
/// has put back for it. When the pause clears the session goes back on the
/// queue and integrates from the tip it finds then.
pub(in super::super) fn wait_again(store: &Store, session_id: &str) {
    match store.return_independent_session_to_awaiting_integration(session_id) {
        Ok(true) => {}
        Ok(false) => log::warn!(
            "Session {session_id}: paused while integrating, but its row was not in that phase"
        ),
        Err(e) => log::warn!(
            "Session {session_id}: could not put its paused integration back in the waiting \
             phase: {e}"
        ),
    }
}

enum Landing {
    /// The commits are on the branch and the session's phase says so.
    Landed,
    /// The worktree is not one to record from. The snapshot is pinned.
    Invalid(String),
    /// The worktree passed, and the row had left `running` before the
    /// phase could be moved: a Stop's own write, or a delete. The snapshot
    /// is pinned.
    RowEnded,
    /// The worktree passed and the snapshot was let go, and then the phase
    /// could not be moved. The commits stay on the branch; the text says
    /// so.
    Unrecorded(String),
}

fn land(turn: &IntegrationTurn, session_id: &str, store: &Store) -> Landing {
    let checked = git::validate_integrated_worktree(
        &turn.main_worktree,
        &turn.branch_name,
        session_id,
        &turn.snapshot,
    );
    match checked {
        Ok(IntegratedWorktree::Landed { head }) => {
            match record_landing(store, &turn.main_worktree, session_id) {
                LandingRecord::Recorded => {
                    log::info!(
                        "Session {session_id}: integrated; the branch is at {}",
                        short(&head)
                    );
                    Landing::Landed
                }
                LandingRecord::RowEnded => {
                    log::info!(
                        "Session {session_id}: its integration passed, but the row had already \
                         left `running`; putting the branch worktree back"
                    );
                    Landing::RowEnded
                }
                LandingRecord::SnapshotKept(why) => Landing::Invalid(why),
                LandingRecord::Unrecorded(why) => Landing::Unrecorded(format!(
                    "The session's commits are on {} (now at {}), but the session could not \
                     be marked as landed: {why}. The commits were left on the branch.",
                    turn.branch_name,
                    short(&head)
                )),
            }
        }
        Ok(IntegratedWorktree::Invalid(why)) => Landing::Invalid(why.to_string()),
        Err(e) => Landing::Invalid(format!("the branch worktree could not be checked ({e})")),
    }
}

/// What became of recording that a session's commits are on its branch.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LandingRecord {
    /// The snapshot is gone and the session's phase is `integrated`.
    Recorded,
    /// The row was no longer a `running` integration. Nothing was done,
    /// and the snapshot is still pinned for the restore.
    RowEnded,
    /// The snapshot could not be deleted, so the landing was not recorded.
    /// It is still pinned for the restore. The text says why.
    SnapshotKept(String),
    /// The snapshot was deleted and the phase then could not be moved, so
    /// there is nothing left to put the branch's worktree back from. The
    /// text says why.
    Unrecorded(String),
}

/// Record that the commits of `session_id` are on its branch: let go of the
/// snapshot of the branch's worktree, then move the session to the
/// integrated phase.
///
/// In that order, so that a snapshot never outlives the landing it was
/// taken for. A snapshot still pinned on a landed session would be
/// restored by the session's next integration, after it is continued, and
/// that restore resets the branch to before the landing. Here a crash
/// between the two writes, or a phase write that fails, leaves a row that
/// has not landed with its commits on the branch and nothing pinned. The
/// session's next attempt finds them there and records the landing
/// without a turn (`preflight::already_on_branch`). A snapshot that cannot
/// be deleted stops the landing from being recorded at all.
///
/// The row is read first, so one that a Stop's own write or a delete ended
/// still has its snapshot to be put back from. The phase write is a
/// compare-and-set on the same condition; a row that ends between the two
/// keeps its commits on the branch ([`LandingRecord::Unrecorded`]).
pub(super) fn record_landing(
    store: &Store,
    main_worktree: &Path,
    session_id: &str,
) -> LandingRecord {
    match store.get_session(session_id) {
        Ok(Some(row))
            if row.status == SessionStatus::Running
                && row.independent_phase == Some(IndependentPhase::Integrating) => {}
        Ok(_) => return LandingRecord::RowEnded,
        Err(e) => {
            return LandingRecord::SnapshotKept(format!(
                "the integration could not be recorded ({e})"
            ))
        }
    }
    if let Err(e) = git::discard_integration_snapshot(main_worktree, session_id) {
        return LandingRecord::SnapshotKept(format!(
            "the snapshot of the branch worktree taken before the integration could not be \
             let go of ({e})"
        ));
    }
    match store.mark_independent_session_integrated(session_id) {
        Ok(true) => LandingRecord::Recorded,
        Ok(false) => LandingRecord::Unrecorded("its row had already ended".to_string()),
        Err(e) => LandingRecord::Unrecorded(e.to_string()),
    }
}

/// Let go of the snapshot of an integration whose worktree needs nothing
/// put back.
pub(super) fn discard_snapshot(main_worktree: &Path, session_id: &str) {
    if let Err(e) = git::discard_integration_snapshot(main_worktree, session_id) {
        log::warn!("Session {session_id}: could not delete its integration snapshot: {e}");
    }
}

/// What a restore did, in words for the session's row.
pub(super) struct Restored {
    pub(super) text: String,
    /// Whether the worktree was left in a state someone has to look at.
    pub(super) needs_attention: bool,
}

impl Restored {
    /// The text, for a row that only carries it when something is wrong.
    pub(super) fn attention(&self) -> Option<String> {
        self.needs_attention.then(|| self.text.clone())
    }
}

/// Put the branch's worktree back to how the turn found it (see
/// [`git::restore_worktree_to_snapshot`]) and say what that did.
pub(super) fn restore_main_worktree(turn: &IntegrationTurn, session_id: &str) -> Restored {
    // The run has held the branch's worktree since the snapshot was taken.
    let outcome = git::restore_worktree_to_snapshot(
        &turn.main_worktree,
        &turn.branch_name,
        session_id,
        SinceSnapshot::Held,
    );
    let restored = describe_restore(turn, session_id, outcome);
    if restored.needs_attention {
        log::error!("Session {session_id}: {}", restored.text);
    } else {
        log::info!("Session {session_id}: {}", restored.text);
    }
    restored
}

fn describe_restore(
    turn: &IntegrationTurn,
    session_id: &str,
    outcome: Result<RestoreOutcome, git::GitError>,
) -> Restored {
    let branch = &turn.branch_name;
    let was_at = short(&turn.snapshot.tip);
    let kept_changes = || -> String {
        if turn.snapshot.tracked_paths.is_empty() {
            return String::new();
        }
        match git::integration_snapshot_namespace(session_id) {
            Ok(namespace) => {
                format!(" The uncommitted changes it had then are kept at {namespace}changes.")
            }
            Err(_) => String::new(),
        }
    };
    match outcome {
        Ok(RestoreOutcome::NothingPinned) => Restored {
            text: "The branch worktree was not changed.".to_string(),
            needs_attention: false,
        },
        Ok(RestoreOutcome::Restored {
            tip, head_before, ..
        }) if head_before != tip => Restored {
            text: format!(
                "The branch worktree was put back to {}, where it was before the integration. \
                 The commits made there since are off the branch and can still be reached from \
                 {head_before}.",
                short(&tip)
            ),
            needs_attention: false,
        },
        Ok(RestoreOutcome::Restored { .. }) => Restored {
            text: "The branch worktree was put back as it was before the integration.".to_string(),
            needs_attention: false,
        },
        Ok(RestoreOutcome::HeadLeftAlone { head, why, .. }) => {
            let what = match why {
                HeadLeftAlone::NotOnBranch {
                    checked_out: Some(other),
                } => format!("The branch worktree is on {other}, not on {branch}"),
                HeadLeftAlone::NotOnBranch { checked_out: None } => {
                    format!("The branch worktree is on a detached HEAD, not on {branch}")
                }
                HeadLeftAlone::DoesNotDescendFromTip | HeadLeftAlone::MovedSinceAttempt { .. } => {
                    format!(
                        "{branch} was moved to {} by something other than the integration",
                        short(&head)
                    )
                }
                // Not from a restore that held the worktree, which is the
                // one this run makes. Said all the same.
                HeadLeftAlone::UncommittedWorkSince { paths } => format!(
                    "The branch worktree has uncommitted changes made since the integration \
                     ({})",
                    paths.join(", ")
                ),
            };
            Restored {
                text: format!(
                    "{what}, so Staged left it as it is and it needs attention. It was at \
                     {was_at} before the integration.{}",
                    kept_changes()
                ),
                needs_attention: true,
            }
        }
        Err(e) => Restored {
            text: format!(
                "The branch worktree could not be put back and needs attention: {e}. It was \
                 at {was_at} before the integration.{} Retrying the integration tries the \
                 restore again.",
                kept_changes()
            ),
            needs_attention: true,
        },
    }
}

pub(super) fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}
