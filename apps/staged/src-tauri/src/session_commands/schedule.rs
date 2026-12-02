//! The branch schedule: what kind of work a session row is on its branch,
//! and which kinds may run beside which.
//!
//! A branch has one worktree, and the serial rule keeps two writers out of
//! it: a commit session or a git pipeline runs alone, a review beside notes,
//! notes beside each other ([`can_start_with_active_branch_sessions`]). The
//! kind of a row is not stored. It is read from the artifact that points at
//! the session, or from its pipeline ([`resolve_branch_session_schedule`]).
//!
//! An independent commit session adds one kind,
//! [`BranchSessionScheduleKind::IndependentImplement`], for the part of its
//! life spent in a side worktree. That kind is outside the serial rule: it
//! starts beside anything and holds nothing back. It is limited by a cap of
//! its own ([`INDEPENDENT_IMPLEMENT_CAP`]) and started by a pass of its own
//! in the drain ([`DrainPass`]). Once its implementation is finished the
//! session is an ordinary exclusive [`BranchSessionScheduleKind::Commit`] on
//! the queue, in the place its start time gives it.
//!
//! The drain, the claim and the start paths that use these rules are in
//! `session_commands.rs`.

use std::collections::HashSet;

use super::{
    branch_session_launch_lock_for, branch_session_start_waits_for_provisioning,
    branch_worktree_operation_in_flight, independent, BranchSessionType, QueuedSessionStartMode,
};
use crate::store::{self, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BranchSessionScheduleKind {
    /// A commit session at work in the branch's own worktree, or waiting for
    /// it. That is every serial commit session, and an independent one from
    /// the moment its implementation is finished: waiting to integrate,
    /// integrating, and landed.
    Commit,
    /// An independent commit session that is still implementing: waiting to
    /// start, or at work in its side worktree. It does not touch the branch's
    /// worktree, so it is no part of the serial rule in either direction
    /// (see [`can_start_with_active_branch_sessions`]); what limits it is
    /// [`INDEPENDENT_IMPLEMENT_CAP`].
    IndependentImplement,
    Note,
    Review,
    CommitPipeline,
    /// A git command pipeline that mutates the branch without producing a
    /// commit (push / force push / pull). Exclusive: it rewrites the remote from
    /// the current worktree, or moves the worktree's HEAD, so the queue starts
    /// nothing beside it (a forced start may still run a note or review; see
    /// `can_force_start_with_active`).
    GitPipeline,
}

impl BranchSessionScheduleKind {
    /// Whether a session of this kind works in the branch's own worktree.
    /// Only an independent session's implementation does not: it has a side
    /// worktree to itself.
    pub(super) fn occupies_branch_worktree(self) -> bool {
        !matches!(self, BranchSessionScheduleKind::IndependentImplement)
    }

    pub(super) fn is_exclusive(self) -> bool {
        matches!(
            self,
            BranchSessionScheduleKind::Commit
                | BranchSessionScheduleKind::CommitPipeline
                | BranchSessionScheduleKind::GitPipeline
        )
    }

    pub(super) fn allows_parallel_instances(self) -> bool {
        matches!(self, BranchSessionScheduleKind::Note)
    }

    pub(super) fn branch_session_type(self) -> Option<BranchSessionType> {
        match self {
            BranchSessionScheduleKind::Commit | BranchSessionScheduleKind::IndependentImplement => {
                Some(BranchSessionType::Commit)
            }
            BranchSessionScheduleKind::Note => Some(BranchSessionType::Note),
            BranchSessionScheduleKind::Review => Some(BranchSessionType::Review),
            BranchSessionScheduleKind::CommitPipeline | BranchSessionScheduleKind::GitPipeline => {
                None
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BranchSessionSchedule {
    pub(super) kind: BranchSessionScheduleKind,
    pub(super) review_id: Option<String>,
}

/// The serial rule: whether `candidate` may start beside the kinds already
/// active on the branch.
///
/// The rule is about the branch's own worktree, so an independent session's
/// implementation is outside it both ways. As a candidate it starts whatever
/// is active, and as an active kind it holds nothing back: an exclusive
/// candidate asks for a worktree nobody is in, and an implementing session
/// is not in it. `running_branch_session_kinds` leaves that kind out of the
/// set it returns, and this ignores it all the same, so a caller that adds a
/// started row's kind to its own copy of the set (as the drain does) cannot
/// turn it into a barrier.
///
/// How many implementations run at once is a separate limit, read from the
/// store (see [`independent_implement_slot_free`]).
pub(super) fn can_start_with_active_branch_sessions(
    candidate: BranchSessionScheduleKind,
    active: &HashSet<BranchSessionScheduleKind>,
) -> bool {
    if !candidate.occupies_branch_worktree() {
        return true;
    }

    if candidate.is_exclusive() {
        return !active.iter().any(|kind| kind.occupies_branch_worktree());
    }

    if active.iter().any(|kind| kind.is_exclusive()) {
        return false;
    }

    candidate.allows_parallel_instances() || !active.contains(&candidate)
}

/// Whether a forced start ("Start now") may run `candidate` beside the kinds
/// already active on the branch.
///
/// This deliberately drops three of the rules
/// `can_start_with_active_branch_sessions` enforces, because jumping them is the
/// whole point of the action: queue order, the one-instance-per-kind rule that
/// keeps a second review or commit from starting beside a running one, and
/// waiting out exclusive work before a note or review starts. Running a queued
/// note or review beside a commit session or a push is the main use case, and
/// neither writes to the worktree.
///
/// One rule stays: beside exclusive work only an exclusive candidate is
/// refused, since two of those would have two writers in the same tree. A
/// commit session or commit pipeline edits it; a pull moves it; a push only
/// reads it, but most push failures (a pre-push hook checking the very tree a
/// commit would be editing, say) hand off to an agent told to fix the tree and
/// push again. A note or review beside any of them may read a tree mid-edit or
/// mid-move — a review stores the tip SHA it recorded at start as reviewed —
/// which is the trade the action makes.
///
/// Reset-to-origin and discard run outside the session queue, so the active
/// set read here cannot carry them; they mark the branch instead (see
/// [`BranchWorktreeOperationGuard`]), and the pre-check and claim refuse every
/// candidate while the marker is set, alongside this function's rule. The
/// trade above does not hold there: a pull leaves the old tip an ancestor of
/// the new one, but a reset throws away the local commits whose tip a review
/// started beside it would record, and the timeline hides a review whose tip
/// is no longer on the branch. Reset and discard take seconds; waiting them
/// out costs little. They are not the only rewrites with this effect: a review
/// forced beside a running squash or rebase (a commit pipeline) can likewise
/// record a tip the rewrite removes, after which
/// `review_is_visible_in_timeline` hides it. That trade is accepted, since
/// those runs are long and hiding reviews of squashed commits is by design.
///
/// An independent session's implementation is not exclusive, so this never
/// refuses it and never counts it against another candidate. Its forced
/// start is held to [`INDEPENDENT_IMPLEMENT_CAP`] instead (see
/// [`queued_start_allowed`]).
pub(super) fn can_force_start_with_active(
    candidate: BranchSessionScheduleKind,
    active: &HashSet<BranchSessionScheduleKind>,
) -> bool {
    !candidate.is_exclusive() || !active.iter().any(|kind| kind.is_exclusive())
}

/// The refusal a forced start reports when `can_force_start_with_active` or
/// the reset/discard marker would not let its row run: an exclusive row (a
/// commit, rebase, squash, push, or pull) beside a commit session or git
/// action, or any row while a reset-to-origin or discard is in flight. A pull,
/// reset, or discard has no stop control, so waiting is offered too.
pub(super) const FORCE_START_BLOCKED_MESSAGE: &str =
    "A commit or git action is running on this branch. Stop it or wait for it to finish.";

pub(super) fn note_session_schedule() -> BranchSessionSchedule {
    BranchSessionSchedule {
        kind: BranchSessionScheduleKind::Note,
        review_id: None,
    }
}

pub(super) fn review_session_schedule(review: &store::Review) -> BranchSessionSchedule {
    BranchSessionSchedule {
        kind: BranchSessionScheduleKind::Review,
        review_id: Some(review.id.clone()),
    }
}

/// Schedule for the kinds that carry no review: the ones that take the
/// branch exclusively (commit sessions and command pipelines), and an
/// independent session's implementation.
pub(super) fn exclusive_session_schedule(kind: BranchSessionScheduleKind) -> BranchSessionSchedule {
    BranchSessionSchedule {
        kind,
        review_id: None,
    }
}

/// How a command-pipeline session is tied to the branch it belongs to.
pub(super) enum PipelineBranchLink {
    /// Rebase/squash: found through the pending-commit artifact they create.
    Commit,
    /// Push/pull: create no artifact, so they record `sessions.branch_id` instead.
    Branch,
}

pub(super) fn pipeline_branch_link(session: &store::Session) -> Option<PipelineBranchLink> {
    match session.pipeline.as_ref()?.kind.as_ref()? {
        store::PipelineKind::Rebase | store::PipelineKind::Squash => {
            Some(PipelineBranchLink::Commit)
        }
        store::PipelineKind::Push | store::PipelineKind::Pull => Some(PipelineBranchLink::Branch),
    }
}

/// How a session row relates to one branch's queue.
pub(super) enum BranchSessionLink {
    /// The row is this branch's work, scheduled as given.
    Scheduled(BranchSessionSchedule),
    /// The row's artifact (or pipeline branch) is on another branch.
    OtherBranch,
    /// Nothing says what the row is: a commit, note or review session whose
    /// artifact was deleted without it, or a pipeline row with no commit or
    /// branch. The row keeps its `branch_id`, so the branch's queue still
    /// lists it. Readers step over such a row rather than fail on it — one
    /// orphan used to abort every drain on its branch for good, since each
    /// kick met it again (see `drain_branch_queue`).
    Unlinked,
}

impl BranchSessionLink {
    pub(super) fn scheduled(self) -> Option<BranchSessionSchedule> {
        match self {
            Self::Scheduled(schedule) => Some(schedule),
            Self::OtherBranch | Self::Unlinked => None,
        }
    }
}

/// The schedule kind of a commit session, which depends on where an
/// independent one is in its life (see [`store::IndependentPhase`]).
///
/// Only the implementing phase is its own kind. A row in any later phase
/// counts as an ordinary commit: waiting to integrate it queues for the
/// branch's worktree, integrating it works there, and landed it is finishing
/// there. A serial session has no phase and is always [`Commit`].
///
/// [`Commit`]: BranchSessionScheduleKind::Commit
pub(super) fn commit_session_schedule_kind(session: &store::Session) -> BranchSessionScheduleKind {
    match session.independent_phase {
        Some(store::IndependentPhase::Implementing) => {
            BranchSessionScheduleKind::IndependentImplement
        }
        Some(
            store::IndependentPhase::AwaitingIntegration
            | store::IndependentPhase::Integrating
            | store::IndependentPhase::Integrated,
        )
        | None => BranchSessionScheduleKind::Commit,
    }
}

/// The kind a stopped session of `session_type` runs as when it is
/// continued: the type's own kind, except that a commit session's depends on
/// its independent phase.
///
/// That differs from the kind its row counts as in one case. An independent
/// session whose commits have landed is not continued in place: it starts
/// its implementation over in a new side worktree (`restart`), so it asks
/// for a parallel slot, where the row it leaves behind counted as an
/// ordinary commit.
pub(super) fn continue_schedule_kind(
    session_type: &BranchSessionType,
    session: &store::Session,
) -> BranchSessionScheduleKind {
    match session_type {
        BranchSessionType::Commit
            if session.independent_phase == Some(store::IndependentPhase::Integrated) =>
        {
            BranchSessionScheduleKind::IndependentImplement
        }
        BranchSessionType::Commit => commit_session_schedule_kind(session),
        BranchSessionType::Note | BranchSessionType::Review => session_type.schedule_kind(),
    }
}

/// What a session row is to `branch_id`'s queue, from the artifact that
/// points at it (or, for a pipeline, from its pipeline kind) and, for a
/// commit session, its independent phase.
pub(super) fn resolve_branch_session_schedule(
    store: &Store,
    branch_id: &str,
    session: &store::Session,
) -> Result<BranchSessionLink, String> {
    use BranchSessionLink::{OtherBranch, Scheduled, Unlinked};

    match pipeline_branch_link(session) {
        Some(PipelineBranchLink::Commit) => {
            let commit = store
                .get_commit_by_session(&session.id)
                .map_err(|e| e.to_string())?;
            return Ok(match commit {
                Some(commit) if commit.branch_id == branch_id => Scheduled(
                    exclusive_session_schedule(BranchSessionScheduleKind::CommitPipeline),
                ),
                Some(_) => OtherBranch,
                None => Unlinked,
            });
        }
        Some(PipelineBranchLink::Branch) => {
            return Ok(match session.branch_id.as_deref() {
                Some(linked) if linked == branch_id => Scheduled(exclusive_session_schedule(
                    BranchSessionScheduleKind::GitPipeline,
                )),
                Some(_) => OtherBranch,
                None => Unlinked,
            });
        }
        None => {}
    }

    if let Some(commit) = store
        .get_commit_by_session(&session.id)
        .map_err(|e| e.to_string())?
    {
        return Ok(if commit.branch_id == branch_id {
            Scheduled(exclusive_session_schedule(commit_session_schedule_kind(
                session,
            )))
        } else {
            OtherBranch
        });
    }

    if let Some(note) = store
        .get_note_by_session(&session.id)
        .map_err(|e| e.to_string())?
    {
        return Ok(if note.branch_id == branch_id {
            Scheduled(note_session_schedule())
        } else {
            OtherBranch
        });
    }

    if let Some(review) = store
        .get_review_by_session(&session.id)
        .map_err(|e| e.to_string())?
    {
        return Ok(if review.branch_id == branch_id {
            Scheduled(review_session_schedule(&review))
        } else {
            OtherBranch
        });
    }

    Ok(Unlinked)
}

/// The kinds at work in the branch's own worktree: what the serial rule
/// reads as active.
///
/// Sessions implementing in side worktrees are left out, so serial commits,
/// notes, reviews and git pipelines start as if they were not there. They
/// are counted on their own, against the cap, by
/// [`independent_implement_slot_free`].
pub(super) fn running_branch_session_kinds(
    store: &Store,
    branch_id: &str,
) -> Result<HashSet<BranchSessionScheduleKind>, String> {
    let running = store
        .get_busy_sessions_for_branch(branch_id)
        .map_err(|e| e.to_string())?;
    let mut active = HashSet::new();
    for session in running {
        if let Some(schedule) =
            resolve_branch_session_schedule(store, branch_id, &session)?.scheduled()
        {
            if schedule.kind.occupies_branch_worktree() {
                active.insert(schedule.kind);
            }
        }
    }
    Ok(active)
}

/// Whether the branch has a row queued for its own worktree: one a new
/// serial start has to line up behind.
///
/// A queued independent implementation is not one. It waits for a parallel
/// slot, not for the worktree, and the drain starts it in a pass of its own
/// (see [`DrainPass`]); [`has_queued_independent_implementation`] is the
/// same question for those rows.
pub(super) fn has_queued_branch_session(store: &Store, branch_id: &str) -> Result<bool, String> {
    has_queued_session_where(store, branch_id, |kind| kind.occupies_branch_worktree())
}

/// Whether the branch has an independent implementation queued: waiting for
/// a parallel slot, or for the drain that starts it.
pub(super) fn has_queued_independent_implementation(
    store: &Store,
    branch_id: &str,
) -> Result<bool, String> {
    has_queued_session_where(store, branch_id, |kind| !kind.occupies_branch_worktree())
}

fn has_queued_session_where(
    store: &Store,
    branch_id: &str,
    counts: impl Fn(BranchSessionScheduleKind) -> bool,
) -> Result<bool, String> {
    let queued = store
        .get_queued_sessions_for_branch(branch_id)
        .map_err(|e| e.to_string())?;

    for session in queued {
        // An unlinked row (see `BranchSessionLink::Unlinked`) is no reason to
        // queue a new start behind it: the drain steps over it too.
        if resolve_branch_session_schedule(store, branch_id, &session)?
            .scheduled()
            .is_some_and(|schedule| counts(schedule.kind))
        {
            return Ok(true);
        }
    }

    Ok(false)
}

/// [`should_queue_branch_session_start_as`] for a serial start of
/// `session_type`. Every start names its kind itself now (an independent
/// commit session's is not its type's), so this is the tests' shorthand.
#[cfg(test)]
pub(crate) fn should_queue_branch_session_start(
    store: &Store,
    branch_id: &str,
    session_type: &BranchSessionType,
) -> Result<bool, String> {
    should_queue_branch_session_start_as(store, branch_id, session_type.schedule_kind())
}

/// Whether a start of `kind` has to join the branch's queue instead of
/// running now. Callers hold the branch launch lock.
///
/// Every kind waits for a branch that has nowhere to run yet. Past that, a
/// kind that works in the branch's worktree queues behind anything already
/// queued for it and behind active work the serial rule refuses it beside.
/// An independent implementation looks at neither: it queues only when the
/// parallel slots are taken, or behind an implementation that is itself
/// still queued, so that those start in the order they were asked for.
pub(super) fn should_queue_branch_session_start_as(
    store: &Store,
    branch_id: &str,
    kind: BranchSessionScheduleKind,
) -> Result<bool, String> {
    if branch_session_start_waits_for_provisioning(store, branch_id)? {
        return Ok(true);
    }

    if !kind.occupies_branch_worktree() {
        return Ok(!independent_implement_slot_free(store, branch_id)?
            || has_queued_independent_implementation(store, branch_id)?);
    }

    if has_queued_branch_session(store, branch_id)? {
        return Ok(true);
    }

    let active = running_branch_session_kinds(store, branch_id)?;
    Ok(!can_start_with_active_branch_sessions(kind, &active))
}

/// Who asked for a stopped session to be run again, which decides what a
/// landed independent session is asked of its branch before it starts its
/// implementation over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartRequest {
    /// A project session's continue, or the resume at launch. The restart
    /// is a start like any other of its kind and keeps the queue's order:
    /// it waits for a slot and behind an implementation that is still
    /// queued ([`should_queue_branch_session_start_as`]).
    InQueueOrder,
    /// The user asked on the session itself: Resume, a follow-up, or a
    /// queued follow-up being sent. It is held to the parallel cap alone
    /// ([`direct_restart_waits`]).
    Direct,
}

/// Whether a landed independent session the user continued directly
/// ([`RestartRequest::Direct`]) has to wait before it starts its
/// implementation over. Callers hold the branch launch lock.
///
/// It waits for a branch that has nowhere to run yet and for a parallel
/// slot, and for nothing else. That is the rule a stopped implementation
/// resumed directly is held to ([`claim_direct_resume`]), for the same
/// reason: the user chose to run this session now, and the cap is about the
/// machine, not about queue order. An implementation still queued on the
/// branch is not a reason to refuse. The drain claims that row under the
/// same lock and against the same count, so the two cannot both take the
/// last slot, and the queued one starts when the next slot is free.
///
/// The app offers Resume on a landed row while a slot is free
/// (`branchRowResumeOffer`), and a session's own pane offers it whatever
/// the branch is doing. Held to the queue's order, the click was refused,
/// with a reason about slots that were not taken, for as long as a queued
/// implementation waited out its start retries.
pub(super) fn direct_restart_waits(store: &Store, branch_id: &str) -> Result<bool, String> {
    Ok(
        branch_session_start_waits_for_provisioning(store, branch_id)?
            || !independent_implement_slot_free(store, branch_id)?,
    )
}

/// How many independent sessions may be implementing on one branch at once.
///
/// Each has a worktree, an agent and whatever builds and tests the agent
/// runs, so the limit is about the machine, not the branch. A session over
/// it stays queued until one of the running ones ends its implementation.
pub(crate) const INDEPENDENT_IMPLEMENT_CAP: usize = 3;

/// The parallel slots left on a branch that has `implementing` sessions at
/// work in side worktrees.
pub(super) fn independent_implement_slots_free(implementing: usize) -> usize {
    INDEPENDENT_IMPLEMENT_CAP.saturating_sub(implementing)
}

/// Whether the branch has a parallel slot for one more independent
/// implementation, read from the store.
///
/// Every way a session becomes `running` in the implementing phase asks
/// this under the branch launch lock, with its `running` write under the
/// same hold of the lock: a new start, the drain's claim, "Start now", a
/// stopped session continued or restarted through `continue_resume_gate`,
/// a rate-limit auto-resume, and a resume or a restart the user asks for
/// directly ([`claim_direct_resume`], [`direct_restart_waits`]). That is
/// what makes the cap hold however those interleave.
pub(crate) fn independent_implement_slot_free(
    store: &Store,
    branch_id: &str,
) -> Result<bool, String> {
    let implementing = store
        .count_implementing_sessions_for_branch(branch_id)
        .map_err(|e| e.to_string())?;
    Ok(independent_implement_slots_free(implementing) > 0)
}

/// What a start is told when the branch's parallel slots are all taken.
pub(super) fn independent_implement_cap_message() -> String {
    format!(
        "This branch already has {INDEPENDENT_IMPLEMENT_CAP} sessions working in parallel. \
         Stop one or wait for one to finish."
    )
}

/// The `running` write of a resume the user asked for directly
/// (`resume_session_for_store`): `Ok(true)` when the row is claimed,
/// `Ok(false)` when it is already running or gone.
///
/// A direct resume asks nothing of the serial rule, for any kind: the
/// user chose to run the session now, and for every session that works in
/// the branch's worktree this is the status compare-and-set it always was,
/// taken without the launch lock.
///
/// A stopped independent session that is still implementing is the one
/// kind it holds back, and only to the parallel cap, which is about the
/// machine and not about queue order. For that row the slot is checked and
/// the row is written under one hold of the branch's launch lock, like
/// every other start of an implementation (see
/// [`independent_implement_slot_free`]), so a resume and the drain's claim
/// of a queued implementation cannot both take the last slot. Without a
/// slot the resume is refused with [`independent_implement_cap_message`]
/// and the row is left as it was.
///
/// The app withholds its Resume button while the slots are taken, but that
/// is a copy of this rule: a second client, a queued follow-up being sent,
/// or a click that raced a start all arrive here.
pub(super) fn claim_direct_resume(
    store: &Store,
    session: &store::Session,
    agent_id_to_clear: Option<&str>,
) -> Result<bool, String> {
    let claim = || {
        store
            .transition_to_running_clearing_agent_id(&session.id, agent_id_to_clear)
            .map_err(|e| e.to_string())
    };
    let implementing = session.independent_phase == Some(store::IndependentPhase::Implementing);
    let Some(branch_id) = session.branch_id.as_deref().filter(|_| implementing) else {
        return claim();
    };

    let launch_lock = branch_session_launch_lock_for(branch_id);
    let _guard = launch_lock.lock().unwrap();
    // A row that is already running holds a slot of its own. It is told it
    // is running, as before, and not that the slots are taken.
    let already_running = match store.get_session(&session.id).map_err(|e| e.to_string())? {
        Some(row) => matches!(
            row.status,
            store::SessionStatus::Running | store::SessionStatus::Disconnected
        ),
        // Deleted since the caller read it: nothing to claim.
        None => true,
    };
    if already_running {
        return Ok(false);
    }
    if !independent_implement_slot_free(store, branch_id)? {
        return Err(independent_implement_cap_message());
    }
    claim()
}

/// The refusal a forced start reports for a row of `kind` its gate would not
/// let run (see [`queued_start_allowed`]).
pub(super) fn force_start_blocked_message(kind: BranchSessionScheduleKind) -> String {
    if kind.occupies_branch_worktree() {
        FORCE_START_BLOCKED_MESSAGE.to_string()
    } else {
        independent_implement_cap_message()
    }
}

/// Why a stopped session of `kind` cannot be continued yet: the reason a
/// new start of that kind would queue.
pub(super) fn continue_blocked_message(kind: BranchSessionScheduleKind) -> String {
    if kind.occupies_branch_worktree() {
        "the branch is provisioning or busy with another session; retry once it is idle".to_string()
    } else {
        format!(
            "the branch is provisioning or already has {INDEPENDENT_IMPLEMENT_CAP} sessions \
             working in parallel; retry once one finishes"
        )
    }
}

/// Whether the branch's live state lets a queued row of `kind` start under
/// `mode`. The claim asks this under the branch launch lock; a pre-check
/// may ask it earlier for an early answer.
pub(super) fn queued_start_allowed(
    store: &Store,
    branch_id: &str,
    kind: BranchSessionScheduleKind,
    mode: QueuedSessionStartMode,
) -> Result<bool, String> {
    // An implementation runs in a worktree of its own: nothing active on the
    // branch refuses it and a reset or discard of the branch's worktree does
    // not reach it, so both modes come down to the cap. "Start now" does not
    // jump that, because the cap is not about queue order.
    if !kind.occupies_branch_worktree() {
        return independent_implement_slot_free(store, branch_id);
    }

    let active = running_branch_session_kinds(store, branch_id)?;
    Ok(match mode {
        // The drain is deliberately not gated on the worktree-operation
        // marker: it only fires on terminal states, so a refusal here
        // would leave the queue stalled until something else drained it.
        // Reset and discard take seconds; a forced start is a row the user
        // picked mid-reset, so it is the one refused, whatever its kind
        // (see `can_force_start_with_active`).
        QueuedSessionStartMode::Drain => can_start_with_active_branch_sessions(kind, &active),
        QueuedSessionStartMode::Force => {
            !branch_worktree_operation_in_flight(branch_id)
                && can_force_start_with_active(kind, &active)
        }
    })
}

/// Flip a queued row to `running` under this process: the write half of a
/// claim, after its gate.
///
/// A session waiting to integrate moves to the integrating phase in the same
/// write, so it is never seen `running` in the waiting phase. Every other
/// row, an independent implementation included, keeps whatever phase it has.
///
/// A queued implementation is given the directory it will run in, in its
/// side worktree, in the same write
/// (`Store::claim_queued_implementation`). The row is `running` from here
/// until that worktree has been created and prepared, and a Stop or a
/// failure in that time must leave a row that says where its worktree is:
/// a Resume is decided by it (`independent::missing_side_worktree_refusal`).
/// The directory is worked out before the write, so a branch it cannot be
/// worked out for is an `Err` that has claimed nothing.
///
/// That claim clears the row's provider metadata, as a claim for a fresh
/// turn does. One thing in it belongs to the session and not to a turn: the
/// retry bookkeeping of an integration a provider limit or the network
/// paused, which came back to the queue with it. It is put back, so a
/// second pause counts as the second.
///
/// Returns `false` when the row was no longer queued.
pub(super) fn claim_queued_session_row(
    store: &Store,
    branch_id: &str,
    session: &store::Session,
) -> Result<bool, String> {
    match session.independent_phase {
        Some(store::IndependentPhase::Implementing) => {
            let working_dir =
                independent::implementation_working_dir(store, branch_id, &session.id)?;
            store
                .claim_queued_implementation(&session.id, &working_dir)
                .map_err(|e| e.to_string())
        }
        Some(store::IndependentPhase::AwaitingIntegration) => {
            let claimed = store
                .claim_independent_session_for_integration(&session.id)
                .map_err(|e| e.to_string())?;
            if claimed {
                carry_auto_recovery_over(store, session);
            }
            Ok(claimed)
        }
        _ => store
            .transition_queued_to_running(&session.id)
            .map_err(|e| e.to_string()),
    }
}

/// Put the retry bookkeeping `session` had before its claim back on its
/// row. Best effort: without it the next pause counts from one again.
fn carry_auto_recovery_over(store: &Store, session: &store::Session) {
    let Some(preserved) = crate::rate_limit_scheduler::preserved_auto_recovery_metadata(
        session.provider_metadata.as_ref(),
    ) else {
        return;
    };
    if let Err(e) = store.merge_session_provider_metadata(&session.id, &preserved) {
        log::warn!(
            "Session {}: could not carry its rate-limit retry state into its integration: {e}",
            session.id
        );
    }
}

/// The two passes a drain makes over a branch's queued rows.
///
/// Independent implementations are looked at first and on their own, up to
/// the cap. The first-in-first-out walk over everything else then steps
/// over them. So a serial row that cannot start is never a barrier to a
/// parallel start, and a parallel row waiting for a slot is never a barrier
/// to serial work. Within each pass the rows keep their queue order, and a
/// pass stops at its first row that cannot start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DrainPass {
    /// Queued independent implementations, oldest first, while a parallel
    /// slot is free.
    Parallel,
    /// Every other queued row, oldest first, up to the first one the serial
    /// rule refuses.
    Fifo,
}

impl DrainPass {
    /// The passes in the order a drain makes them.
    pub(super) const ORDER: [DrainPass; 2] = [DrainPass::Parallel, DrainPass::Fifo];

    /// The pass that looks at rows of `kind`.
    pub(super) fn for_kind(kind: BranchSessionScheduleKind) -> DrainPass {
        if kind.occupies_branch_worktree() {
            DrainPass::Fifo
        } else {
            DrainPass::Parallel
        }
    }

    /// The pass that looks at a queued row, told from the row alone.
    ///
    /// Only a row in the implementing phase can resolve to
    /// [`BranchSessionScheduleKind::IndependentImplement`], so this agrees
    /// with [`Self::for_kind`] on every row that resolves at all, and a
    /// drain can skip a row a pass is not for without reading its artifact.
    pub(super) fn for_row(session: &store::Session) -> DrainPass {
        Self::for_kind(commit_session_schedule_kind(session))
    }
}

/// The drain's scan as a pure function: the queued rows a drain would start,
/// in the order it would start them, on a branch with `active` kinds at work
/// in its worktree and `implementing` sessions in side worktrees.
#[cfg(test)]
pub(super) fn drainable_session_ids(
    queued: &[(String, BranchSessionSchedule)],
    active: &mut HashSet<BranchSessionScheduleKind>,
    mut implementing: usize,
) -> Vec<String> {
    let mut drainable = Vec::new();
    for pass in DrainPass::ORDER {
        for (session_id, schedule) in queued {
            if DrainPass::for_kind(schedule.kind) != pass {
                continue;
            }
            let startable = match pass {
                DrainPass::Parallel => independent_implement_slots_free(implementing) > 0,
                DrainPass::Fifo => can_start_with_active_branch_sessions(schedule.kind, active),
            };
            if !startable {
                break;
            }

            drainable.push(session_id.clone());
            match pass {
                DrainPass::Parallel => implementing += 1,
                DrainPass::Fifo => {
                    active.insert(schedule.kind);
                }
            }
        }
    }
    drainable
}

/// [`drainable_session_ids`] on a branch with nothing implementing in
/// parallel.
#[cfg(test)]
pub(super) fn drainable_session_ids_for_active_set(
    queued: &[(String, BranchSessionSchedule)],
    active: &mut HashSet<BranchSessionScheduleKind>,
) -> Vec<String> {
    drainable_session_ids(queued, active, 0)
}

#[cfg(test)]
mod tests;
