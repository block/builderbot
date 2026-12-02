//! The end of an integration turn: record what landed, or put the branch's
//! worktree back.

use std::path::{Path, PathBuf};

use crate::git::{
    self, HeadLeftAlone, IntegratedWorktree, KeptFiles, RestoreFailed, RestoreOutcome, SetAside,
    SinceSnapshot, WorktreeSnapshot,
};
use crate::store::{CompletionReason, IndependentPhase, MessageRole, SessionStatus, Store};

use super::super::late_stop::{self, TerminalDecision};
use super::literal::{code_block, code_span, quoted, shell_word};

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
    /// `HEAD` of the session's side worktree before the turn: the last of
    /// the commits the turn was asked to land.
    pub(super) side_head: String,
    /// The session's side worktree. Its `HEAD` is read again when a
    /// landing is recorded: the prompt has the agent commit what the
    /// implementation left uncommitted there and land that too, so the
    /// last of the session's commits may no longer be `side_head`.
    pub(super) side_worktree: PathBuf,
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
            side_head: "2222222222222222222222222222222222222222".to_string(),
            side_worktree: PathBuf::from("/nonexistent/side-worktree"),
        }
    }
}

/// How an integration turn was settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) struct Settled {
    /// The decision the run records.
    pub(in super::super) decision: TerminalDecision,
    /// What someone has to be told about the branch's worktree: settling
    /// could not leave it as it should be, or took work out of it that is
    /// now only in a kept commit. It is in the decision's error already,
    /// and is kept here as well because a Stop that lands after this
    /// replaces the whole decision: see [`decision_after_late_stop`].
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
///   turn's message gains what was done to the worktree. A stopped or
///   paused one gains it only where there is something to say: the
///   worktree needs attention, or the restore took something out of it and
///   kept it under a ref ([`Restored::to_report`]).
///
/// The row's text is not where that last part stays. A paused row is put
/// back on the queue when its limit clears, with nobody asked, and that
/// clears the text; so does every Retry. Where a restore kept work, the
/// session's transcript says it too ([`note_kept_work`]), and keeps saying
/// it once the session has landed.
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
                let restored = restore_main_worktree(turn, session_id, store);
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
                    attention: restored.to_report(),
                }
            }
            Landing::RowEnded => {
                let restored = restore_main_worktree(turn, session_id, store);
                Settled {
                    decision: (
                        SessionStatus::Cancelled.as_str(),
                        restored.to_report(),
                        CompletionReason::Interrupted,
                        None,
                    ),
                    attention: restored.to_report(),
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

    let restored = restore_main_worktree(turn, session_id, store);
    let error = if status == SessionStatus::Error.as_str() {
        Some(match error {
            Some(error) => format!("{error} {}", restored.text),
            None => restored.text.clone(),
        })
    } else {
        // A stopped or paused row says nothing of a worktree that is back
        // as it was with nothing taken out of it. One that is not, or that
        // had something set aside, has to say so somewhere.
        match (error, restored.to_report()) {
            (Some(error), Some(report)) => Some(format!("{error} {report}")),
            (error, report) => error.or(report),
        }
    };
    Settled {
        decision: (status, error, reason, recovery),
        attention: restored.to_report(),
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
            let side_head = side_head_now(turn, session_id);
            let landed = Landed {
                side_head: &side_head,
                at: &head,
            };
            match record_landing(store, &turn.main_worktree, session_id, Some(landed)) {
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

/// `HEAD` of the session's side worktree as it is now, at the end of the
/// turn, which is the commit a landing is marked under.
///
/// Not the one the preflight read. The mark is looked up by the session's
/// next attempt under the `HEAD` it finds in the side worktree then
/// (`preflight::already_on_branch`), and the turn may have moved it: the
/// prompt's first step for files the implementation left uncommitted is
/// to commit them there and land the new `HEAD`. A mark under the old one
/// would say nothing to that attempt, and a landing whose pick was
/// resolved by hand is one git cannot find without it. A side worktree
/// that cannot be read falls back to what the preflight read.
fn side_head_now(turn: &IntegrationTurn, session_id: &str) -> String {
    match git::get_head_sha(&turn.side_worktree) {
        Ok(head) => head,
        Err(e) => {
            log::warn!(
                "Session {session_id}: could not read HEAD of its side worktree to mark the \
                 landing under ({e}); marking it under {}, which it was at before the turn",
                short(&turn.side_head)
            );
            turn.side_head.clone()
        }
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

/// Where a landing put the session's commits, for [`record_landing`] to
/// mark.
#[derive(Debug, Clone, Copy)]
pub(super) struct Landed<'a> {
    /// `HEAD` of the session's side worktree: the last of its own commits.
    pub(super) side_head: &'a str,
    /// The commit of the branch that is the last of them there.
    pub(super) at: &'a str,
}

/// Record that the commits of `session_id` are on its branch: mark the
/// landing in the clone, let go of the snapshot of the branch's worktree,
/// then move the session to the integrated phase.
///
/// The snapshot goes before the phase is written, so that a snapshot never
/// outlives the landing it was taken for. A snapshot still pinned on a
/// landed session would be restored by the session's next integration,
/// after it is continued, and that restore resets the branch to before the
/// landing. Here a crash between the two writes, or a phase write that
/// fails, leaves a row that has not landed with its commits on the branch
/// and nothing pinned.
///
/// The mark is what tells the session's next attempt that this happened
/// ([`git::mark_landing`], read by `preflight::already_on_branch`): it is
/// written first, at `landed`, and deleted once the phase says the same.
/// Git alone can often tell that the commits are there, but not for a pick
/// that was resolved by hand. A mark that cannot be written stops the
/// landing from being recorded at all, and so does a snapshot that cannot
/// be deleted. `landed` is `None` for a landing that was itself found by
/// its mark or by git, which needs no new one.
///
/// A landing is also when the commits kept for the session start to count
/// their time ([`git::restamp_kept_refs`]): until now the row has kept
/// them, whatever their age. Their refs are given the new time before the
/// phase is written, while the row still keeps them. The sweep at launch
/// (`independent_cleanup::sweep_kept_refs_in`) runs beside the queue, and
/// lets go of an old ref the moment its row reads as landed: written the
/// other way round, a sweep that read the row between the two would delete
/// the ref this was about to renew, and leave the commit with none. A
/// landing that then fails to record has only had the time moved on refs
/// its row goes on keeping.
///
/// The row is read first, so one that a Stop's own write or a delete ended
/// still has its snapshot to be put back from. The phase write is a
/// compare-and-set on the same condition; a row that ends between the two
/// keeps its commits on the branch ([`LandingRecord::Unrecorded`]).
pub(super) fn record_landing(
    store: &Store,
    main_worktree: &Path,
    session_id: &str,
    landed: Option<Landed<'_>>,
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
    if let Some(landed) = landed {
        if let Err(e) = git::mark_landing(main_worktree, session_id, landed.side_head, landed.at) {
            return LandingRecord::SnapshotKept(format!(
                "the landing could not be marked in the repository ({e})"
            ));
        }
    }
    if let Err(e) = git::discard_integration_snapshot(main_worktree, session_id) {
        // The caller takes the commits back off the branch.
        discard_landing_marks(main_worktree, session_id);
        return LandingRecord::SnapshotKept(format!(
            "the snapshot of the branch worktree taken before the integration could not be \
             let go of ({e})"
        ));
    }
    #[cfg(test)]
    if seams::record_is_cut_short() {
        return LandingRecord::Unrecorded("the write was cut short by a test".to_string());
    }
    // Once the phase is written the row no longer keeps the session's kept
    // commits, so their time runs from here and not from when each was
    // kept. Before the write, not after: see above.
    if let Err(e) = git::restamp_kept_refs(main_worktree, session_id) {
        log::warn!(
            "Session {session_id}: could not count the time of its kept commits from its \
             landing: {e}"
        );
    }
    match store.mark_independent_session_integrated(session_id) {
        Ok(true) => {
            #[cfg(test)]
            seams::the_phase_is_written();
            discard_landing_marks(main_worktree, session_id);
            LandingRecord::Recorded
        }
        Ok(false) => LandingRecord::Unrecorded("its row had already ended".to_string()),
        Err(e) => LandingRecord::Unrecorded(e.to_string()),
    }
}

/// What a test reaches into [`record_landing`] with.
#[cfg(test)]
pub(super) mod seams {
    use std::cell::{Cell, RefCell};

    thread_local! {
        static CUT_SHORT: Cell<bool> = const { Cell::new(false) };
        static ONCE_WRITTEN: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// The next landing recorded from this thread stops where a crash or a
    /// failed write would stop it: the mark written, the snapshot let go,
    /// and the phase never moved.
    pub(in super::super) fn cut_the_next_record_short() {
        CUT_SHORT.with(|cut| cut.set(true));
    }

    pub(super) fn record_is_cut_short() -> bool {
        CUT_SHORT.with(|cut| cut.replace(false))
    }

    /// The next landing recorded from this thread runs `then` the moment
    /// its row reads as landed, before it does anything else: where
    /// something that runs beside the landing, and goes by the row, gets
    /// its first look at a landed one.
    pub(in super::super) fn once_the_phase_is_written(then: impl FnOnce() + 'static) {
        ONCE_WRITTEN.with(|once| *once.borrow_mut() = Some(Box::new(then)));
    }

    pub(super) fn the_phase_is_written() {
        if let Some(then) = ONCE_WRITTEN.with(|once| once.borrow_mut().take()) {
            then();
        }
    }
}

/// Delete the session's landing marks. One that stays is harmless: it
/// speaks only for the commits it was written for, and only while the
/// commit it names is on the branch.
fn discard_landing_marks(main_worktree: &Path, session_id: &str) {
    if let Err(e) = git::discard_landing_marks(main_worktree, session_id) {
        log::warn!("Session {session_id}: could not delete its landing mark: {e}");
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
    /// What became of the worktree, and where anything taken out of it is.
    pub(super) text: String,
    /// Whether the worktree was left in a state someone has to look at.
    pub(super) needs_attention: bool,
    /// Whether the restore took something out of the worktree that is now
    /// only in a kept commit, which the text names.
    pub(super) set_aside: bool,
    /// Where that is and how to get it back, when `set_aside`: what the
    /// text says of it, written for the session's transcript
    /// ([`set_aside_note`]).
    pub(super) pointer: Option<String>,
}

impl Restored {
    /// The text, for a row that carries it only when there is something
    /// to say: the worktree needs attention, or work was set aside.
    pub(super) fn to_report(&self) -> Option<String> {
        (self.needs_attention || self.set_aside).then(|| self.text.clone())
    }
}

/// Put the branch's worktree back to how the turn found it (see
/// [`git::restore_worktree_to_snapshot`]) and say what that did. Where it
/// took something out of the worktree, the session's transcript is told
/// where that is ([`note_kept_work`]).
pub(super) fn restore_main_worktree(
    turn: &IntegrationTurn,
    session_id: &str,
    store: &Store,
) -> Restored {
    // The run has held the branch's worktree since the snapshot was taken.
    let outcome = git::restore_worktree_to_snapshot(
        &turn.main_worktree,
        &turn.branch_name,
        session_id,
        SinceSnapshot::Held,
    );
    let restored = describe_restore(turn, session_id, outcome);
    if let Some(pointer) = &restored.pointer {
        note_kept_work(store, session_id, pointer);
    }
    if restored.needs_attention {
        log::error!("Session {session_id}: {}", restored.text);
    } else if restored.set_aside {
        log::warn!("Session {session_id}: {}", restored.text);
    } else {
        log::info!("Session {session_id}: {}", restored.text);
    }
    restored
}

fn describe_restore(
    turn: &IntegrationTurn,
    session_id: &str,
    outcome: Result<RestoreOutcome, RestoreFailed>,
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
    // What the restore took out, said after whatever else there is to say.
    let said = |text: String, set_aside: Option<&SetAside>, needs_attention: bool| Restored {
        text: match set_aside {
            Some(set_aside) => format!("{text} {}", set_aside_text(set_aside)),
            None => text,
        },
        needs_attention,
        set_aside: set_aside.is_some(),
        pointer: set_aside.map(set_aside_note),
    };
    let outcome = outcome
        .map(|outcome| match outcome {
            RestoreOutcome::Restored {
                tip,
                aborted,
                head_before,
                removed_untracked,
                set_aside,
            } => RestoreOutcome::Restored {
                tip,
                aborted,
                head_before,
                removed_untracked,
                set_aside: worth_saying(turn, set_aside),
            },
            RestoreOutcome::HeadLeftAlone {
                tip,
                aborted,
                head,
                why,
                set_aside,
            } => RestoreOutcome::HeadLeftAlone {
                tip,
                aborted,
                head,
                why,
                set_aside: worth_saying(turn, set_aside),
            },
            RestoreOutcome::NothingPinned => RestoreOutcome::NothingPinned,
        })
        .map_err(|RestoreFailed { error, set_aside }| RestoreFailed {
            error,
            set_aside: worth_saying(turn, set_aside.map(|set_aside| *set_aside)).map(Box::new),
        });
    match outcome {
        Ok(RestoreOutcome::NothingPinned) => said(
            "The branch worktree was not changed.".to_string(),
            None,
            false,
        ),
        Ok(RestoreOutcome::Restored {
            tip,
            head_before,
            set_aside,
            ..
        }) => {
            let put_back = if head_before != tip {
                format!(
                    "The branch worktree was put back to {}, where it was before the \
                     integration.",
                    short(&tip)
                )
            } else {
                "The branch worktree was put back as it was before the integration.".to_string()
            };
            said(put_back, set_aside.as_ref(), false)
        }
        Ok(RestoreOutcome::HeadLeftAlone {
            head,
            why,
            aborted,
            set_aside,
            ..
        }) => {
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
                    named(&paths)
                ),
            };
            let ended = aborted
                .map(|operation| format!(" The {operation} that was in progress there was ended."))
                .unwrap_or_default();
            said(
                format!(
                    "{what}, so Staged did not reset it and it needs attention.{ended} It was \
                     at {was_at} before the integration.{}",
                    kept_changes()
                ),
                set_aside.as_ref(),
                true,
            )
        }
        Err(RestoreFailed { error, set_aside }) => said(
            format!(
                "The branch worktree could not be put back and needs attention: {error}. It \
                 was at {was_at} before the integration.{} Retrying the integration tries the \
                 restore again.",
                kept_changes()
            ),
            set_aside.as_deref(),
            true,
        ),
    }
}

/// What of `set_aside` a row has to say. Commits that came off the branch
/// and are the session's own, as its side worktree still has them, are
/// not work anyone could miss: a fast-forward that a Stop beat leaves
/// exactly those. Everything else is said.
fn worth_saying(turn: &IntegrationTurn, set_aside: Option<SetAside>) -> Option<SetAside> {
    let mut set_aside = set_aside?;
    set_aside.commits.retain(|kept| {
        !git::is_ancestor(&turn.main_worktree, &kept.commit, &turn.side_head).unwrap_or(false)
    });
    (set_aside.changes.is_some() || !set_aside.commits.is_empty()).then_some(set_aside)
}

/// Where what a restore took out of the branch's worktree is, and how to
/// get it back, for a session's row, which shows it as plain text
/// ([`set_aside_note`] is the same for its transcript). Every caller that
/// reports a restore says this, whatever else became of the restore: the
/// kept commits may be the only place that work is.
///
/// The commits are named in full, with the namespace their refs are in.
/// Not the refs themselves: a ref is renamed when its time is counted
/// again (`git::restamp_kept_refs`), and this text is read long after.
///
/// **Every command in it works as printed**, run where it says, against
/// whatever the restore left, in `sh` and in zsh, with `extendedglob` set
/// or not ([`shell_word`], [`quoted`]). So there is no `git stash apply`: the kept
/// commit holds the worktree's whole uncommitted state, the snapshot's own
/// changes with it, and the restore has just put those back, so the apply
/// stops at the first file both have (`Your local changes to the following
/// files would be overwritten by merge`), after it has written the
/// untracked files, which then stop the next try. `git restore` takes the
/// named files from the commit as they were on disk, over whatever is at
/// those paths, and stages nothing. It is given only paths the commit has
/// ([`SetAside::untracked`], [`SetAside::deleted`]): one path it does not
/// know fails the whole command.
pub(super) fn set_aside_text(set_aside: &SetAside) -> String {
    set_aside_said(set_aside, false)
}

/// [`set_aside_text`] for the session's transcript ([`note_kept_work`]),
/// which the chat pane renders as Markdown: the same words, with every
/// file name and every command written so that it is shown as it is.
pub(super) fn set_aside_note(set_aside: &SetAside) -> String {
    set_aside_said(set_aside, true)
}

fn set_aside_said(set_aside: &SetAside, markdown: bool) -> String {
    let mut said = Vec::new();
    if let Some(kept) = &set_aside.changes {
        said.push(format!(
            "What was uncommitted in the branch worktree and was not there before the \
             integration ({}) was taken out of it and is kept in the commit {commit}, under \
             {}.{} That commit's first parent is where the branch was.",
            names(&set_aside.paths, markdown),
            kept.namespace(),
            bring_back(
                &set_aside_files(set_aside),
                &kept.commit,
                "the branch worktree",
                markdown
            ),
            commit = kept.commit,
        ));
    }
    for kept in &set_aside.commits {
        said.push(format!(
            "The commits that were on the branch up to {} are off it and are kept under {}.",
            kept.commit,
            kept.namespace()
        ));
    }
    said.join(" ")
}

/// The files a restore set aside, by where in the kept commit each one is:
/// the restore knows which they are, and they are not all that commit
/// holds.
fn set_aside_files(set_aside: &SetAside) -> KeptFiles {
    let among = |paths: &[String], path: &String| paths.contains(path);
    KeptFiles {
        tracked: set_aside
            .paths
            .iter()
            .filter(|path| !among(&set_aside.untracked, path) && !among(&set_aside.deleted, path))
            .cloned()
            .collect(),
        untracked: set_aside.untracked.clone(),
        deleted: set_aside.deleted.clone(),
    }
}

/// How to take `files` back out of `commit`, the one that holds them, with
/// commands to run at the top of `into`: a sentence that starts with a
/// space, or nothing when the commit has no file to take.
///
/// `markdown` is for a text the chat pane renders ([`note_kept_work`]):
/// each command to copy is a code block of its own there, and each file
/// name a code span. A row's text is shown as it is written, and has the
/// commands between backticks.
pub(super) fn bring_back(files: &KeptFiles, commit: &str, into: &str, markdown: bool) -> String {
    let tracked: Vec<&str> = files.tracked.iter().map(String::as_str).collect();
    let untracked: Vec<&str> = files.untracked.iter().map(String::as_str).collect();
    // The tracked files are the commit's own tree, and the ones git did
    // not track are its third parent's.
    let restore = |source: &str, paths: &[&str], all: String| {
        let words: Vec<String> = paths
            .iter()
            .take(NAMED_PATHS)
            .map(|path| shell_word(path))
            .collect();
        let rest = match paths.len() {
            count if count > NAMED_PATHS => format!(
                " (the first {NAMED_PATHS} of {count} files; `{all}` lists them all, and the \
                 same command takes any of them)"
            ),
            _ => String::new(),
        };
        let command = format!(
            "git --literal-pathspecs restore --source={source} --worktree -- {}",
            words.join(" ")
        );
        if markdown {
            format!("{}{}", code_block(&command), rest.trim_start())
        } else {
            format!(" `{command}`{rest}")
        }
    };
    // The names a listing prints are for reading: without `quotePath` git
    // writes one that is not ASCII as octal escapes.
    let tracked_command = (!tracked.is_empty()).then(|| {
        restore(
            commit,
            &tracked,
            format!(
                "git -c core.quotePath=false diff --name-only --diff-filter=d {} {commit}",
                quoted(&format!("{commit}^1"))
            ),
        )
    });
    let third_parent = quoted(&format!("{commit}^3"));
    let untracked_command = (!untracked.is_empty()).then(|| {
        restore(
            &third_parent,
            &untracked,
            format!("git -c core.quotePath=false ls-tree -r --name-only {third_parent}"),
        )
    });
    let commands = match (tracked_command, untracked_command) {
        (Some(tracked), Some(untracked)) => {
            format!("{tracked} and, for the files git did not track,{untracked}")
        }
        (Some(command), None) | (None, Some(command)) => command,
        (None, None) => String::new(),
    };
    let mut said = String::new();
    if !commands.is_empty() {
        // A sentence that ends in a code block ends there.
        let stop = if markdown { "\n\n" } else { "." };
        said.push_str(&format!(
            " To put the files back as they were, over what is at those paths now, run at the \
             top of {into}:{}{stop}",
            commands.trim_end()
        ));
    }
    if !files.deleted.is_empty() {
        said.push_str(&format!(
            " Not on disk then, so the commit has no file for them: {}.",
            names(&files.deleted, markdown)
        ));
    }
    said
}

/// Say in the session's transcript where work is that Staged kept under
/// one of the session's kept refs: `pointer` names the commit and how to
/// get the work back.
///
/// The chat pane renders the transcript as Markdown, so `pointer` is
/// written for that ([`set_aside_note`], `bring_back` and [`names`] with
/// `markdown`): a file name outside a code span is read as markup
/// (`src/__init__.py` shows a bold "init"), and a command in a code span
/// is cut short by a backtick or a line break in a name.
///
/// The row's error text says it first, and does not last. A paused
/// integration is put back on the queue when its limit clears, a row a
/// dead owner left is put back by the resume at launch, and every Retry
/// starts by clearing the text, whether or not anyone read it; a row that
/// lands has no text at all. The transcript is the part of a session the
/// app shows for as long as the session exists, in any state, and a row in
/// it is never rewritten. So the pointer goes there as a message of
/// Staged's own (`agent::writer::KEPT_WORK_NOTE_EVENT`, which keeps it out
/// of what a later load of the conversation is matched against), and is
/// still there once the session is queued again and after it lands.
///
/// The same pointer is written once: a restore that is tried again over a
/// worktree nothing has touched keeps the same commit and says the same
/// thing.
pub(super) fn note_kept_work(store: &Store, session_id: &str, pointer: &str) {
    let days = crate::branches::independent_cleanup::KEPT_REF_LIFETIME.as_secs() / (24 * 60 * 60);
    let note = format!(
        "A note from Staged, not from the agent, about work it kept while landing this \
         session's commits. {pointer} Staged keeps a commit under refs/staged/kept/ until \
         {days} days after its session has landed or been deleted."
    );
    match store.add_authored_session_message_once(
        session_id,
        MessageRole::Assistant,
        &note,
        crate::agent::writer::KEPT_WORK_NOTE_EVENT,
    ) {
        Ok(_) => {}
        Err(e) => log::error!(
            "Session {session_id}: could not say in its transcript where kept work is: {e}. \
             {pointer}"
        ),
    }
}

/// How many paths a text names before it counts the rest.
const NAMED_PATHS: usize = 10;

/// `paths` for a row's text, which is shown as it is written.
pub(super) fn named(paths: &[String]) -> String {
    names(paths, false)
}

/// [`named`], or with `markdown` the same list for a text the chat pane
/// renders, each name a code span ([`code_span`]).
pub(super) fn names(paths: &[String], markdown: bool) -> String {
    let listed = paths
        .iter()
        .take(NAMED_PATHS)
        .map(|path| match markdown {
            true => code_span(path),
            false => path.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    match paths.len().saturating_sub(NAMED_PATHS) {
        0 => listed,
        more => format!("{listed} and {more} more"),
    }
}

pub(super) fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}
