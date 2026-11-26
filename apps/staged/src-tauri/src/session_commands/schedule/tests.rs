//! Scheduling tests for independent commit sessions: the serial rule with
//! the new kind in it, the drain's two passes and the parallel cap, the
//! order sessions integrate in, and the gates a start goes through.
//!
//! No row can be in an independent phase until a later change adds the way
//! in, so the first half of these pin that nothing moved for the sessions
//! that exist today: the rule and the drain scan are compared, case by
//! case, with copies of what they were before.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use rusqlite::params;

use super::super::{
    branch_session_launch_lock_for, claim_startable_queued_sessions, continue_resume_gate,
    forced_start_precheck, BranchWorktreeOperationGuard, ContinueOutcome, ForcedStartPrecheck,
    QueuedSessionClaim, QueuedSessionStart,
};
use super::*;
use crate::session_runner::SessionRegistry;
use crate::store::{CompletionReason, IndependentPhase, SessionStatus};

use BranchSessionScheduleKind as Kind;

/// The kinds that existed before independent sessions: all of them work in
/// the branch's own worktree.
const SERIAL_KINDS: [Kind; 5] = [
    Kind::Commit,
    Kind::Note,
    Kind::Review,
    Kind::CommitPipeline,
    Kind::GitPipeline,
];

/// Every set of serial kinds.
fn serial_kind_sets() -> Vec<HashSet<Kind>> {
    (0u32..1 << SERIAL_KINDS.len())
        .map(|bits| {
            SERIAL_KINDS
                .iter()
                .enumerate()
                .filter(|(i, _)| bits & (1 << i) != 0)
                .map(|(_, kind)| *kind)
                .collect()
        })
        .collect()
}

/// `can_start_with_active_branch_sessions` as it was before the
/// independent kind was added.
fn serial_rule_before(candidate: Kind, active: &HashSet<Kind>) -> bool {
    if candidate.is_exclusive() {
        return active.is_empty();
    }
    if active.iter().any(|kind| kind.is_exclusive()) {
        return false;
    }
    candidate.allows_parallel_instances() || !active.contains(&candidate)
}

/// `can_force_start_with_active` as it was before the independent kind was
/// added.
fn force_rule_before(candidate: Kind, active: &HashSet<Kind>) -> bool {
    !candidate.is_exclusive() || !active.iter().any(|kind| kind.is_exclusive())
}

/// The drain scan as it was before it had two passes.
fn drain_scan_before(
    queued: &[(String, BranchSessionSchedule)],
    active: &HashSet<Kind>,
) -> Vec<String> {
    let mut active = active.clone();
    let mut drainable = Vec::new();
    for (session_id, schedule) in queued {
        if !serial_rule_before(schedule.kind, &active) {
            break;
        }
        drainable.push(session_id.clone());
        active.insert(schedule.kind);
    }
    drainable
}

fn row(id: &str, kind: Kind) -> (String, BranchSessionSchedule) {
    (
        id.to_string(),
        BranchSessionSchedule {
            kind,
            review_id: None,
        },
    )
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

// ── The rules, as pure functions ────────────────────────────────────────────

#[test]
fn the_serial_rule_is_unchanged_for_the_kinds_that_existed() {
    for active in serial_kind_sets() {
        for candidate in SERIAL_KINDS {
            assert_eq!(
                can_start_with_active_branch_sessions(candidate, &active),
                serial_rule_before(candidate, &active),
                "{candidate:?} beside {active:?}"
            );
            assert_eq!(
                can_force_start_with_active(candidate, &active),
                force_rule_before(candidate, &active),
                "forced {candidate:?} beside {active:?}"
            );
        }
    }
}

#[test]
fn an_implementation_starts_beside_anything() {
    for mut active in serial_kind_sets() {
        assert!(
            can_start_with_active_branch_sessions(Kind::IndependentImplement, &active),
            "beside {active:?}"
        );
        assert!(
            can_force_start_with_active(Kind::IndependentImplement, &active),
            "forced beside {active:?}"
        );
        // Beside other implementations too: the cap limits those, not the rule.
        active.insert(Kind::IndependentImplement);
        assert!(can_start_with_active_branch_sessions(
            Kind::IndependentImplement,
            &active
        ));
    }
}

/// An implementation in the active set changes no answer, for any candidate
/// beside any other work: it is not in the worktree the rule is about.
#[test]
fn a_running_implementation_holds_nothing_back() {
    for active in serial_kind_sets() {
        let mut with_implementation = active.clone();
        with_implementation.insert(Kind::IndependentImplement);
        for candidate in SERIAL_KINDS {
            assert_eq!(
                can_start_with_active_branch_sessions(candidate, &with_implementation),
                can_start_with_active_branch_sessions(candidate, &active),
                "{candidate:?} beside {active:?} and an implementation"
            );
            assert_eq!(
                can_force_start_with_active(candidate, &with_implementation),
                can_force_start_with_active(candidate, &active),
                "forced {candidate:?} beside {active:?} and an implementation"
            );
        }
    }
}

#[test]
fn only_an_implementation_is_outside_the_branch_worktree() {
    for kind in SERIAL_KINDS {
        assert!(kind.occupies_branch_worktree(), "{kind:?}");
        assert_eq!(DrainPass::for_kind(kind), DrainPass::Fifo, "{kind:?}");
    }
    assert!(!Kind::IndependentImplement.occupies_branch_worktree());
    assert!(!Kind::IndependentImplement.is_exclusive());
    assert_eq!(
        DrainPass::for_kind(Kind::IndependentImplement),
        DrainPass::Parallel
    );
    // It is still a commit session: same artifact, identity and prompt.
    assert!(matches!(
        Kind::IndependentImplement.branch_session_type(),
        Some(BranchSessionType::Commit)
    ));
}

#[test]
fn the_cap_is_three_implementations_a_branch() {
    assert_eq!(INDEPENDENT_IMPLEMENT_CAP, 3);
    assert_eq!(independent_implement_slots_free(0), 3);
    assert_eq!(independent_implement_slots_free(2), 1);
    assert_eq!(independent_implement_slots_free(3), 0);
    // More than the cap can be running: a resume the user asks for directly
    // is not scheduled.
    assert_eq!(independent_implement_slots_free(5), 0);
}

// ── The drain scan, as a pure function ──────────────────────────────────────

/// Every queue of up to four serial rows, on every active set: the scan
/// with two passes starts what the single first-in-first-out walk started.
#[test]
fn the_drain_scan_is_unchanged_without_independent_rows() {
    let mut queues: Vec<Vec<Kind>> = vec![vec![]];
    let mut longest = queues.clone();
    for _ in 0..4 {
        longest = longest
            .iter()
            .flat_map(|queue| {
                SERIAL_KINDS.iter().map(move |kind| {
                    let mut queue = queue.clone();
                    queue.push(*kind);
                    queue
                })
            })
            .collect();
        queues.extend(longest.iter().cloned());
    }
    assert_eq!(queues.len(), 1 + 5 + 25 + 125 + 625);

    for active in serial_kind_sets() {
        for queue in &queues {
            let queued: Vec<_> = queue
                .iter()
                .enumerate()
                .map(|(i, kind)| row(&format!("row-{i}"), *kind))
                .collect();
            let expected = drain_scan_before(&queued, &active);
            assert_eq!(
                drainable_session_ids_for_active_set(&queued, &mut active.clone()),
                expected,
                "{queue:?} on {active:?}"
            );
            // Implementations already running change nothing either.
            assert_eq!(
                drainable_session_ids(&queued, &mut active.clone(), INDEPENDENT_IMPLEMENT_CAP),
                expected,
                "{queue:?} on {active:?} with the parallel slots taken"
            );
        }
    }
}

#[test]
fn drain_scan_starts_implementations_up_to_the_cap() {
    let queued: Vec<_> = (1..=5)
        .map(|i| row(&format!("impl-{i}"), Kind::IndependentImplement))
        .collect();

    assert_eq!(
        drainable_session_ids(&queued, &mut HashSet::new(), 0),
        ids(&["impl-1", "impl-2", "impl-3"])
    );
    assert_eq!(
        drainable_session_ids(&queued, &mut HashSet::new(), 2),
        ids(&["impl-1"])
    );
    assert!(drainable_session_ids(&queued, &mut HashSet::new(), 3).is_empty());
}

#[test]
fn drain_scan_starts_implementations_beside_a_running_commit() {
    let queued = vec![
        row("commit-2", Kind::Commit),
        row("impl-1", Kind::IndependentImplement),
        row("note", Kind::Note),
        row("impl-2", Kind::IndependentImplement),
    ];
    let mut active = HashSet::from([Kind::Commit]);

    // The queued commit waits for the running one and holds the note behind
    // it. Neither holds the implementations.
    assert_eq!(
        drainable_session_ids(&queued, &mut active, 0),
        ids(&["impl-1", "impl-2"])
    );
    assert_eq!(active, HashSet::from([Kind::Commit]));
}

#[test]
fn an_implementation_without_a_slot_is_no_barrier_to_serial_work() {
    let queued = vec![
        row("impl", Kind::IndependentImplement),
        row("note-1", Kind::Note),
        row("note-2", Kind::Note),
        row("commit", Kind::Commit),
    ];

    assert_eq!(
        drainable_session_ids(&queued, &mut HashSet::new(), INDEPENDENT_IMPLEMENT_CAP),
        ids(&["note-1", "note-2"])
    );

    // Oldest in the queue and still not in the way of the commit behind it.
    let queued = vec![
        row("impl", Kind::IndependentImplement),
        row("commit", Kind::Commit),
    ];
    assert_eq!(
        drainable_session_ids(&queued, &mut HashSet::new(), INDEPENDENT_IMPLEMENT_CAP),
        ids(&["commit"])
    );
}

/// Implementations started by a scan are no barrier to the serial rows the
/// same scan looks at next.
#[test]
fn drain_scan_starts_parallel_and_serial_rows_in_one_go() {
    let queued = vec![
        row("impl-1", Kind::IndependentImplement),
        row("commit", Kind::Commit),
        row("impl-2", Kind::IndependentImplement),
        row("note", Kind::Note),
    ];

    assert_eq!(
        drainable_session_ids(&queued, &mut HashSet::new(), 0),
        ids(&["impl-1", "impl-2", "commit"])
    );
}

// ── Store-level fixtures ────────────────────────────────────────────────────

struct Fixture {
    store: Arc<Store>,
    branch: store::Branch,
    /// The next `created_at`, so the queue order of the rows a test makes is
    /// the order it made them in, whatever the clock's resolution.
    next_created_at: Cell<i64>,
}

fn fixture() -> Fixture {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let workdir = store::Workdir::new(&branch.project_id, "/tmp/staged-schedule-test-worktree")
        .with_branch(&branch.id);
    store.create_workdir(&workdir).unwrap();
    Fixture {
        store,
        branch,
        next_created_at: Cell::new(1_000),
    }
}

impl Fixture {
    fn insert(&self, session: store::Session) -> store::Session {
        let session = session.with_branch(&self.branch.id);
        self.store.create_session(&session).unwrap();
        let created_at = self.next_created_at.get();
        self.next_created_at.set(created_at + 1_000);
        self.store
            .hold_connection()
            .execute(
                "UPDATE sessions SET created_at = ?1 WHERE id = ?2",
                params![created_at, session.id],
            )
            .unwrap();
        session
    }

    fn with_status(&self, prompt: &str, status: SessionStatus) -> store::Session {
        match status {
            SessionStatus::Queued => store::Session::new_queued(prompt),
            SessionStatus::Running => store::Session::new_running(prompt, Path::new("/tmp")),
            other => panic!("unsupported fixture status: {}", other.as_str()),
        }
    }

    /// An ordinary commit session, in the branch's own worktree.
    fn serial_commit(&self, status: SessionStatus) -> store::Session {
        let session = self.insert(self.with_status("commit", status));
        self.link_commit(&session);
        session
    }

    fn note(&self, status: SessionStatus) -> store::Session {
        let session = self.insert(self.with_status("note", status));
        let note = store::Note::new(&self.branch.id, "note", "").with_session(&session.id);
        self.store.create_note(&note).unwrap();
        session
    }

    fn review(&self, status: SessionStatus) -> store::Session {
        let session = self.insert(self.with_status("review", status));
        let review = store::Review::new(&self.branch.id, "abc123", store::ReviewScope::Branch)
            .with_session(&session.id);
        self.store.create_review(&review).unwrap();
        session
    }

    fn push(&self, status: SessionStatus) -> store::Session {
        let mut session = self.with_status("push", status);
        session.pipeline =
            Some(store::PipelineExecution::from_steps(&[]).with_kind(store::PipelineKind::Push));
        self.insert(session)
    }

    /// An independent commit session in the implementing phase: waiting to
    /// start (`Queued`) or at work in its side worktree (`Running`).
    fn independent(&self, status: SessionStatus) -> store::Session {
        let session = match status {
            SessionStatus::Queued => store::Session::new_queued("parallel"),
            SessionStatus::Running => {
                store::Session::new_running("parallel", Path::new("/tmp/staged-schedule-side"))
                    .with_agent("agent-parallel")
            }
            other => panic!("unsupported fixture status: {}", other.as_str()),
        }
        .as_independent();
        let session = self.insert(session);
        self.link_commit(&session);
        session
    }

    /// An independent session whose implementation is finished: parked on
    /// the queue, waiting to integrate.
    fn awaiting_integration(&self) -> store::Session {
        let session = self.independent(SessionStatus::Running);
        self.park(&session.id);
        session
    }

    fn link_commit(&self, session: &store::Session) {
        let commit = store::Commit::new_pending(&self.branch.id).with_session(&session.id);
        self.store.create_commit(&commit).unwrap();
    }

    /// End an implementation turn with commits: back on the queue.
    fn park(&self, id: &str) {
        assert!(self
            .store
            .park_independent_session_for_integration(id)
            .unwrap());
    }

    /// End a running session's turn.
    fn complete(&self, id: &str) {
        assert!(self
            .store
            .transition_from_running(id, SessionStatus::Completed, None, None)
            .unwrap());
    }

    /// Land a running integration and end its turn.
    fn land(&self, id: &str) {
        assert!(self.store.mark_independent_session_integrated(id).unwrap());
        self.complete(id);
    }

    fn stop(&self, id: &str) {
        self.store
            .update_session_status(
                id,
                SessionStatus::Cancelled,
                None,
                Some(&CompletionReason::Interrupted),
            )
            .unwrap();
    }

    fn session(&self, id: &str) -> store::Session {
        self.store.get_session(id).unwrap().unwrap()
    }

    fn status(&self, id: &str) -> SessionStatus {
        self.session(id).status
    }

    fn kind(&self, session: &store::Session) -> Kind {
        resolve_branch_session_schedule(&self.store, &self.branch.id, &self.session(&session.id))
            .unwrap()
            .scheduled()
            .expect("the row is this branch's work")
            .kind
    }

    fn active(&self) -> HashSet<Kind> {
        running_branch_session_kinds(&self.store, &self.branch.id).unwrap()
    }

    /// One drain of the branch's queue: the ids it started, in order.
    fn drain(&self) -> Vec<String> {
        claim_startable_queued_sessions(&self.store, &self.branch.id).unwrap()
    }

    fn should_queue(&self, kind: Kind) -> bool {
        should_queue_branch_session_start_as(&self.store, &self.branch.id, kind).unwrap()
    }

    fn claim(
        &self,
        session: &store::Session,
        kind: Kind,
        mode: QueuedSessionStartMode,
    ) -> QueuedSessionStart {
        QueuedSessionClaim::new(&self.branch.id, &session.id, kind, mode)
            .claim(&self.store)
            .unwrap()
    }
}

fn id_list(sessions: &[&store::Session]) -> Vec<String> {
    sessions.iter().map(|session| session.id.clone()).collect()
}

// ── What kind a row is ──────────────────────────────────────────────────────

#[test]
fn a_commit_session_is_its_own_kind_only_while_implementing() {
    let f = fixture();

    let serial = f.serial_commit(SessionStatus::Queued);
    assert_eq!(f.kind(&serial), Kind::Commit);

    let waiting_to_start = f.independent(SessionStatus::Queued);
    assert_eq!(f.kind(&waiting_to_start), Kind::IndependentImplement);

    let session = f.independent(SessionStatus::Running);
    assert_eq!(f.kind(&session), Kind::IndependentImplement);

    // Stopped, it keeps its phase and so its kind: that is what the continue
    // gate reads.
    let stopped = f.independent(SessionStatus::Running);
    f.stop(&stopped.id);
    assert_eq!(f.kind(&stopped), Kind::IndependentImplement);

    f.park(&session.id);
    assert_eq!(
        f.session(&session.id).independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
    assert_eq!(f.kind(&session), Kind::Commit);

    assert!(f
        .store
        .claim_independent_session_for_integration(&session.id)
        .unwrap());
    assert_eq!(f.kind(&session), Kind::Commit);

    assert!(f
        .store
        .mark_independent_session_integrated(&session.id)
        .unwrap());
    assert_eq!(f.kind(&session), Kind::Commit);
}

#[test]
fn the_pass_told_from_a_row_agrees_with_the_pass_of_its_kind() {
    let f = fixture();
    let rows = [
        f.serial_commit(SessionStatus::Queued),
        f.note(SessionStatus::Queued),
        f.review(SessionStatus::Queued),
        f.push(SessionStatus::Queued),
        f.independent(SessionStatus::Queued),
        f.awaiting_integration(),
    ];

    for session in &rows {
        let session = f.session(&session.id);
        assert_eq!(
            DrainPass::for_row(&session),
            DrainPass::for_kind(f.kind(&session)),
            "{:?} {:?}",
            session.prompt,
            session.independent_phase
        );
    }
}

#[test]
fn running_implementations_are_left_out_of_the_active_set() {
    let f = fixture();
    f.independent(SessionStatus::Running);
    f.independent(SessionStatus::Running);
    assert!(f.active().is_empty());

    f.note(SessionStatus::Running);
    assert_eq!(f.active(), HashSet::from([Kind::Note]));
}

#[test]
fn an_integrating_session_is_active_as_a_commit() {
    let f = fixture();
    let session = f.awaiting_integration();
    assert!(f.active().is_empty(), "a queued row is not active");

    assert_eq!(f.drain(), id_list(&[&session]));

    assert_eq!(f.active(), HashSet::from([Kind::Commit]));
    // Landed and not yet ended, it still has the worktree.
    assert!(f
        .store
        .mark_independent_session_integrated(&session.id)
        .unwrap());
    assert_eq!(f.active(), HashSet::from([Kind::Commit]));
}

// ── Whether a new start queues ──────────────────────────────────────────────

#[test]
fn serial_starts_do_not_queue_behind_implementations() {
    let f = fixture();
    f.independent(SessionStatus::Running);
    f.independent(SessionStatus::Running);
    f.independent(SessionStatus::Running);
    // A fourth, waiting for a slot.
    f.independent(SessionStatus::Queued);

    assert!(!has_queued_branch_session(&f.store, &f.branch.id).unwrap());
    for session_type in [
        BranchSessionType::Commit,
        BranchSessionType::Note,
        BranchSessionType::Review,
    ] {
        assert!(
            !should_queue_branch_session_start(&f.store, &f.branch.id, &session_type).unwrap(),
            "{}",
            session_type.as_str()
        );
    }
}

#[test]
fn an_implementation_does_not_queue_behind_serial_work() {
    let f = fixture();
    f.serial_commit(SessionStatus::Running);
    f.serial_commit(SessionStatus::Queued);
    f.push(SessionStatus::Queued);

    assert!(f.should_queue(Kind::Commit));
    assert!(!f.should_queue(Kind::IndependentImplement));
}

#[test]
fn an_implementation_queues_when_the_parallel_slots_are_taken() {
    let f = fixture();
    let first = f.independent(SessionStatus::Running);
    f.independent(SessionStatus::Running);
    assert!(!f.should_queue(Kind::IndependentImplement));

    f.independent(SessionStatus::Running);
    assert!(f.should_queue(Kind::IndependentImplement));

    // A stopped implementation has given its slot up.
    f.stop(&first.id);
    assert!(!f.should_queue(Kind::IndependentImplement));
}

#[test]
fn a_parked_implementation_frees_its_slot() {
    let f = fixture();
    let first = f.independent(SessionStatus::Running);
    f.independent(SessionStatus::Running);
    f.independent(SessionStatus::Running);
    assert!(f.should_queue(Kind::IndependentImplement));

    f.park(&first.id);

    assert!(!f.should_queue(Kind::IndependentImplement));
    // Parked, it is queued for the worktree, so serial starts line up
    // behind it.
    assert!(has_queued_branch_session(&f.store, &f.branch.id).unwrap());
    assert!(f.should_queue(Kind::Note));
}

/// Implementations start in the order they were asked for: a new one does
/// not take the slot an older queued one is about to be given.
#[test]
fn an_implementation_queues_behind_one_that_is_still_queued() {
    let f = fixture();
    f.independent(SessionStatus::Queued);

    assert!(has_queued_independent_implementation(&f.store, &f.branch.id).unwrap());
    assert!(f.should_queue(Kind::IndependentImplement));
    // A session waiting to integrate is not one of those.
    let f = fixture();
    f.awaiting_integration();
    assert!(!has_queued_independent_implementation(&f.store, &f.branch.id).unwrap());
    assert!(!f.should_queue(Kind::IndependentImplement));
}

#[test]
fn every_kind_queues_on_a_branch_with_no_worktree() {
    let store = Arc::new(Store::in_memory().unwrap());
    let project = store::Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = store::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();

    for kind in SERIAL_KINDS.into_iter().chain([Kind::IndependentImplement]) {
        assert!(
            should_queue_branch_session_start_as(&store, &branch.id, kind).unwrap(),
            "{kind:?}"
        );
    }
}

// ── The drain, against the store ────────────────────────────────────────────

#[test]
fn drain_starts_implementations_beside_a_running_commit() {
    let f = fixture();
    let running = f.serial_commit(SessionStatus::Running);
    let first = f.independent(SessionStatus::Queued);
    let queued_commit = f.serial_commit(SessionStatus::Queued);
    let second = f.independent(SessionStatus::Queued);

    assert_eq!(f.drain(), id_list(&[&first, &second]));

    assert_eq!(f.status(&running.id), SessionStatus::Running);
    assert_eq!(f.status(&queued_commit.id), SessionStatus::Queued);
    for session in [&first, &second] {
        let row = f.session(&session.id);
        assert_eq!(row.status, SessionStatus::Running);
        assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
        assert_eq!(row.owner_pid, Some(std::process::id()));
    }
    // The commit still has the worktree to itself, as the rule reads it.
    assert_eq!(f.active(), HashSet::from([Kind::Commit]));
}

#[test]
fn drain_holds_implementations_to_the_cap() {
    let f = fixture();
    let rows: Vec<_> = (0..5)
        .map(|_| f.independent(SessionStatus::Queued))
        .collect();

    assert_eq!(f.drain(), id_list(&[&rows[0], &rows[1], &rows[2]]));
    assert!(f.drain().is_empty(), "the slots are taken");
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        INDEPENDENT_IMPLEMENT_CAP
    );

    // One ends its implementation with commits: its slot goes to the next
    // in line, and it integrates in the same drain.
    f.park(&rows[1].id);
    assert_eq!(f.drain(), id_list(&[&rows[3], &rows[1]]));
    assert_eq!(
        f.session(&rows[1].id).independent_phase,
        Some(IndependentPhase::Integrating)
    );

    // One is stopped: the last one starts.
    f.stop(&rows[0].id);
    assert_eq!(f.drain(), id_list(&[&rows[4]]));
}

#[test]
fn a_blocked_serial_row_is_no_barrier_to_a_parallel_start() {
    let f = fixture();
    f.serial_commit(SessionStatus::Running);
    // Ahead of the implementation in the queue, and not going anywhere.
    let commit = f.serial_commit(SessionStatus::Queued);
    let push = f.push(SessionStatus::Queued);
    let implementation = f.independent(SessionStatus::Queued);

    assert_eq!(f.drain(), id_list(&[&implementation]));
    assert_eq!(f.status(&commit.id), SessionStatus::Queued);
    assert_eq!(f.status(&push.id), SessionStatus::Queued);
}

#[test]
fn a_parallel_row_waiting_for_a_slot_is_no_barrier_to_serial_work() {
    let f = fixture();
    for _ in 0..INDEPENDENT_IMPLEMENT_CAP {
        f.independent(SessionStatus::Running);
    }
    // Oldest in the queue, with no slot to start in.
    let waiting = f.independent(SessionStatus::Queued);
    let note = f.note(SessionStatus::Queued);
    let review = f.review(SessionStatus::Queued);
    let commit = f.serial_commit(SessionStatus::Queued);

    assert_eq!(f.drain(), id_list(&[&note, &review]));
    assert_eq!(f.status(&waiting.id), SessionStatus::Queued);
    // The commit waits for the note and review, as it always has.
    assert_eq!(f.status(&commit.id), SessionStatus::Queued);

    f.complete(&note.id);
    f.complete(&review.id);
    assert_eq!(f.drain(), id_list(&[&commit]));
    assert_eq!(f.status(&waiting.id), SessionStatus::Queued);
}

/// The branch ends up in the order the sessions were started, whichever
/// finishes implementing first.
#[test]
fn sessions_integrate_in_the_order_they_were_started() {
    let f = fixture();
    let a = f.independent(SessionStatus::Queued);
    let b = f.serial_commit(SessionStatus::Queued);
    let c = f.independent(SessionStatus::Queued);

    // Both implementations start, and so does the serial commit between
    // them: nothing is in the branch's worktree.
    assert_eq!(f.drain(), id_list(&[&a, &c, &b]));

    // The later one finishes implementing first, then the earlier one.
    f.park(&c.id);
    f.park(&a.id);
    assert!(f.drain().is_empty(), "the serial commit has the worktree");

    f.complete(&b.id);
    assert_eq!(
        f.drain(),
        id_list(&[&a]),
        "one integration at a time, oldest first"
    );
    let row = f.session(&a.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrating));
    assert_eq!(f.status(&c.id), SessionStatus::Queued);
    assert!(f.drain().is_empty());

    f.land(&a.id);
    assert_eq!(f.drain(), id_list(&[&c]));
    f.land(&c.id);
    assert!(f.drain().is_empty());
    assert!(f.active().is_empty());
}

/// A session that is not ready when its turn comes does not hold the queue:
/// later rows run, and it takes the next slot once it is ready.
#[test]
fn a_session_still_implementing_does_not_hold_the_queue() {
    let f = fixture();
    let slow = f.independent(SessionStatus::Running);
    let serial = f.serial_commit(SessionStatus::Queued);
    let quick = f.awaiting_integration();
    let last = f.serial_commit(SessionStatus::Queued);

    // Started first and still implementing: the rows behind it go ahead.
    assert_eq!(f.drain(), id_list(&[&serial]));
    f.complete(&serial.id);
    assert_eq!(f.drain(), id_list(&[&quick]));

    // It finishes while the other integrates, and waits. It is never the
    // reason a running session is stopped.
    f.park(&slow.id);
    assert!(f.drain().is_empty());
    assert_eq!(f.status(&quick.id), SessionStatus::Running);

    // Then it has the next slot, ahead of the row that was queued before it
    // was ready but started after it.
    f.land(&quick.id);
    assert_eq!(f.drain(), id_list(&[&slow]));
    f.land(&slow.id);
    assert_eq!(f.drain(), id_list(&[&last]));
}

#[test]
fn a_session_waiting_to_integrate_queues_like_a_serial_commit() {
    let f = fixture();
    let note = f.note(SessionStatus::Running);
    let waiting = f.awaiting_integration();
    let review = f.review(SessionStatus::Queued);

    // Exclusive: it waits for the note, and the review waits behind it.
    assert!(f.drain().is_empty());

    f.complete(&note.id);
    assert_eq!(f.drain(), id_list(&[&waiting]));
    assert_eq!(f.status(&review.id), SessionStatus::Queued);
    // And nothing serial starts beside an integration.
    for kind in SERIAL_KINDS {
        assert!(f.should_queue(kind), "{kind:?}");
    }
    assert!(!f.should_queue(Kind::IndependentImplement));
}

#[test]
fn several_sessions_finishing_at_once_integrate_one_at_a_time() {
    let f = fixture();
    let first = f.awaiting_integration();
    let second = f.awaiting_integration();
    let third = f.awaiting_integration();

    for session in [&first, &second, &third] {
        assert_eq!(f.drain(), id_list(&[session]));
        assert!(f.drain().is_empty());
        f.land(&session.id);
    }
}

#[test]
fn drain_is_unchanged_for_serial_rows() {
    let f = fixture();
    let note_1 = f.note(SessionStatus::Queued);
    let note_2 = f.note(SessionStatus::Queued);
    let commit = f.serial_commit(SessionStatus::Queued);
    let note_3 = f.note(SessionStatus::Queued);

    assert_eq!(f.drain(), id_list(&[&note_1, &note_2]));
    for session in [&note_1, &note_2] {
        let row = f.session(&session.id);
        assert_eq!(row.status, SessionStatus::Running);
        assert_eq!(row.independent_phase, None);
    }
    assert!(f.drain().is_empty());

    f.complete(&note_1.id);
    f.complete(&note_2.id);
    assert_eq!(f.drain(), id_list(&[&commit]));
    assert_eq!(f.session(&commit.id).independent_phase, None);
    assert_eq!(f.status(&note_3.id), SessionStatus::Queued);
}

// ── The claim ───────────────────────────────────────────────────────────────

#[test]
fn claiming_a_session_waiting_to_integrate_moves_its_phase_in_the_same_write() {
    let f = fixture();
    let session = f.awaiting_integration();

    assert_eq!(
        f.claim(&session, Kind::Commit, QueuedSessionStartMode::Drain),
        QueuedSessionStart::Started
    );

    let row = f.session(&session.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Integrating));
    assert_eq!(row.owner_pid, Some(std::process::id()));
    // The conversation the integration resumes.
    assert_eq!(row.agent_id.as_deref(), Some("agent-parallel"));
}

#[test]
fn claiming_an_implementation_is_held_to_the_cap_in_both_modes() {
    for mode in [QueuedSessionStartMode::Drain, QueuedSessionStartMode::Force] {
        let f = fixture();
        f.serial_commit(SessionStatus::Running);
        f.independent(SessionStatus::Running);
        f.independent(SessionStatus::Running);
        let third = f.independent(SessionStatus::Queued);
        let fourth = f.independent(SessionStatus::Queued);

        // Beside a running commit, while a slot is free.
        assert_eq!(
            f.claim(&third, Kind::IndependentImplement, mode),
            QueuedSessionStart::Started,
            "{mode:?}"
        );
        assert_eq!(
            f.session(&third.id).independent_phase,
            Some(IndependentPhase::Implementing)
        );

        assert_eq!(
            f.claim(&fourth, Kind::IndependentImplement, mode),
            QueuedSessionStart::Blocked,
            "{mode:?}"
        );
        assert_eq!(f.status(&fourth.id), SessionStatus::Queued);
    }
}

#[test]
fn a_forced_implementation_is_told_about_the_cap_not_about_a_commit() {
    let f = fixture();
    for _ in 0..INDEPENDENT_IMPLEMENT_CAP {
        f.independent(SessionStatus::Running);
    }
    let waiting = f.independent(SessionStatus::Queued);

    let err = forced_start_precheck(&f.store, &f.branch.id, &waiting.id).unwrap_err();

    assert_eq!(err, force_start_blocked_message(Kind::IndependentImplement));
    assert_eq!(err, independent_implement_cap_message());
    assert!(err.contains("3 sessions working in parallel"), "{err}");
    assert_ne!(err, FORCE_START_BLOCKED_MESSAGE);
    for kind in SERIAL_KINDS {
        assert_eq!(
            force_start_blocked_message(kind),
            FORCE_START_BLOCKED_MESSAGE
        );
    }
}

/// A reset or discard of the branch's worktree refuses every other forced
/// start. It does not reach a side worktree.
#[test]
fn a_forced_implementation_is_not_held_by_a_reset_of_the_branch_worktree() {
    let f = fixture();
    let implementation = f.independent(SessionStatus::Queued);
    let note = f.note(SessionStatus::Queued);
    let _reset = BranchWorktreeOperationGuard::acquire(&f.branch.id);

    assert_eq!(
        forced_start_precheck(&f.store, &f.branch.id, &note.id).unwrap_err(),
        FORCE_START_BLOCKED_MESSAGE
    );
    assert!(matches!(
        forced_start_precheck(&f.store, &f.branch.id, &implementation.id).unwrap(),
        ForcedStartPrecheck::Proceed { .. }
    ));
    assert_eq!(
        f.claim(
            &implementation,
            Kind::IndependentImplement,
            QueuedSessionStartMode::Force
        ),
        QueuedSessionStart::Started
    );
}

/// "Start now" on a session waiting to integrate follows the forced-start
/// rule for exclusive rows: beside a note or review, not beside a commit.
#[test]
fn forcing_a_session_waiting_to_integrate_follows_the_rule_for_exclusive_rows() {
    let f = fixture();
    let note = f.note(SessionStatus::Running);
    let waiting = f.awaiting_integration();
    let ForcedStartPrecheck::Proceed { schedule, .. } =
        forced_start_precheck(&f.store, &f.branch.id, &waiting.id).unwrap()
    else {
        panic!("a queued row beside a note may be forced");
    };
    assert_eq!(schedule.kind, Kind::Commit);

    f.complete(&note.id);
    f.serial_commit(SessionStatus::Running);
    assert_eq!(
        forced_start_precheck(&f.store, &f.branch.id, &waiting.id).unwrap_err(),
        FORCE_START_BLOCKED_MESSAGE
    );
    assert_eq!(
        f.claim(&waiting, Kind::Commit, QueuedSessionStartMode::Force),
        QueuedSessionStart::Blocked
    );
    assert_eq!(
        f.session(&waiting.id).independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );
}

/// A caller that looked at the row while it waited to implement, and claims
/// it after it has come back to wait to integrate, would gate an exclusive
/// row by the parallel cap. Its claim finds a different row and stands down.
#[test]
fn a_claim_made_for_one_wait_does_not_take_the_row_in_the_other() {
    let f = fixture();
    f.serial_commit(SessionStatus::Running);
    let session = f.independent(SessionStatus::Queued);
    let stale = QueuedSessionClaim::new(
        &f.branch.id,
        &session.id,
        Kind::IndependentImplement,
        QueuedSessionStartMode::Drain,
    );

    // Another drain starts it, and its implementation ends with commits.
    assert_eq!(f.drain(), id_list(&[&session]));
    f.park(&session.id);

    assert_eq!(stale.claim(&f.store).unwrap(), QueuedSessionStart::Skipped);
    let row = f.session(&session.id);
    assert_eq!(row.status, SessionStatus::Queued);
    assert_eq!(
        row.independent_phase,
        Some(IndependentPhase::AwaitingIntegration)
    );

    // The other way round is refused the same way.
    let f = fixture();
    let session = f.independent(SessionStatus::Queued);
    assert_eq!(
        f.claim(&session, Kind::Commit, QueuedSessionStartMode::Drain),
        QueuedSessionStart::Skipped
    );
    assert_eq!(f.status(&session.id), SessionStatus::Queued);
}

#[test]
fn claiming_a_serial_commit_is_unchanged() {
    let f = fixture();
    let first = f.serial_commit(SessionStatus::Queued);
    let second = f.serial_commit(SessionStatus::Queued);

    assert_eq!(
        f.claim(&first, Kind::Commit, QueuedSessionStartMode::Drain),
        QueuedSessionStart::Started
    );
    let row = f.session(&first.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, None);
    assert_eq!(row.owner_pid, Some(std::process::id()));

    for mode in [QueuedSessionStartMode::Drain, QueuedSessionStartMode::Force] {
        assert_eq!(
            f.claim(&second, Kind::Commit, mode),
            QueuedSessionStart::Blocked,
            "{mode:?}"
        );
    }
    // A row that is no longer queued is skipped, not refused.
    assert_eq!(
        f.claim(&first, Kind::Commit, QueuedSessionStartMode::Drain),
        QueuedSessionStart::Skipped
    );
}

// ── Continuing a stopped session ────────────────────────────────────────────

/// A stopped session with a conversation and a working directory that
/// exists (for an independent one, a side worktree that was made, so with
/// its base), which is what the continue gate asks for before the schedule.
fn stopped(f: &Fixture, session: store::Session, dir: &Path) -> store::Session {
    f.store
        .hold_connection()
        .execute(
            "UPDATE sessions SET working_dir = ?1, agent_id = 'agent-stopped' WHERE id = ?2",
            params![dir.to_string_lossy(), session.id],
        )
        .unwrap();
    if session.independent_phase.is_some() {
        assert!(f
            .store
            .set_session_independent_base_sha(
                &session.id,
                "1111111111111111111111111111111111111111"
            )
            .unwrap());
    }
    f.stop(&session.id);
    f.session(&session.id)
}

fn blocked_reason(outcome: ContinueOutcome) -> String {
    assert_eq!(outcome.delivery(), "blocked");
    outcome.reason().unwrap().to_string()
}

#[test]
fn a_stopped_implementation_continues_while_the_branch_is_busy() {
    let f = fixture();
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(SessionRegistry::new());
    let implementation = stopped(&f, f.independent(SessionStatus::Running), dir.path());
    let serial = stopped(&f, f.serial_commit(SessionStatus::Running), dir.path());
    f.serial_commit(SessionStatus::Running);
    f.serial_commit(SessionStatus::Queued);

    // The serial session is held by the branch, as before.
    let reason = blocked_reason(
        continue_resume_gate(&f.store, &registry, serial.clone())
            .unwrap()
            .unwrap_err(),
    );
    assert_eq!(
        reason,
        "the branch is provisioning or busy with another session; retry once it is idle"
    );
    assert_eq!(f.status(&serial.id), SessionStatus::Cancelled);

    // The implementation is not: it resumes in its side worktree.
    let claim = continue_resume_gate(&f.store, &registry, implementation.clone())
        .unwrap()
        .expect("the implementation is claimed");
    assert_eq!(claim.session.id, implementation.id);
    let row = f.session(&implementation.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
}

#[test]
fn a_stopped_implementation_waits_for_a_parallel_slot() {
    let f = fixture();
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(SessionRegistry::new());
    let implementation = stopped(&f, f.independent(SessionStatus::Running), dir.path());
    let running: Vec<_> = (0..INDEPENDENT_IMPLEMENT_CAP)
        .map(|_| f.independent(SessionStatus::Running))
        .collect();

    let reason = blocked_reason(
        continue_resume_gate(&f.store, &registry, implementation.clone())
            .unwrap()
            .unwrap_err(),
    );
    assert!(
        reason.contains("3 sessions working in parallel"),
        "{reason}"
    );
    assert_eq!(f.status(&implementation.id), SessionStatus::Cancelled);

    f.park(&running[0].id);
    assert!(
        continue_resume_gate(&f.store, &registry, implementation.clone())
            .unwrap()
            .is_ok()
    );
    assert_eq!(
        f.store
            .count_implementing_sessions_for_branch(&f.branch.id)
            .unwrap(),
        INDEPENDENT_IMPLEMENT_CAP
    );
}

// ── Resuming a stopped session directly ─────────────────────────────────────

/// An independent session that was stopped while implementing: its row is
/// `cancelled` in the implementing phase, as a Stop leaves it.
fn stopped_implementation(f: &Fixture) -> store::Session {
    let session = f.independent(SessionStatus::Running);
    f.stop(&session.id);
    f.session(&session.id)
}

fn implementing(f: &Fixture) -> usize {
    f.store
        .count_implementing_sessions_for_branch(&f.branch.id)
        .unwrap()
}

/// The Resume button and a queued follow-up go straight to the row's claim,
/// not through the continue gate. That claim holds a stopped implementation
/// to the cap too, and leaves the row as it was when it refuses.
#[test]
fn a_direct_resume_of_a_stopped_implementation_waits_for_a_parallel_slot() {
    let f = fixture();
    let stopped = stopped_implementation(&f);
    let running: Vec<_> = (0..INDEPENDENT_IMPLEMENT_CAP)
        .map(|_| f.independent(SessionStatus::Running))
        .collect();

    let refused = claim_direct_resume(&f.store, &stopped, None).unwrap_err();

    assert_eq!(refused, independent_implement_cap_message());
    let row = f.session(&stopped.id);
    assert_eq!(row.status, SessionStatus::Cancelled);
    assert_eq!(row.updated_at, stopped.updated_at, "nothing was written");
    assert_eq!(implementing(&f), INDEPENDENT_IMPLEMENT_CAP);

    // A slot comes free when one of the others finishes implementing.
    f.park(&running[0].id);
    assert!(claim_direct_resume(&f.store, &stopped, None).unwrap());
    let row = f.session(&stopped.id);
    assert_eq!(row.status, SessionStatus::Running);
    assert_eq!(row.independent_phase, Some(IndependentPhase::Implementing));
    assert_eq!(implementing(&f), INDEPENDENT_IMPLEMENT_CAP);
}

/// The branch being busy is no reason to refuse it: only the cap is asked.
#[test]
fn a_direct_resume_of_a_stopped_implementation_ignores_the_serial_rule() {
    let f = fixture();
    let stopped = stopped_implementation(&f);
    f.serial_commit(SessionStatus::Running);
    f.serial_commit(SessionStatus::Queued);
    f.independent(SessionStatus::Running);

    assert!(claim_direct_resume(&f.store, &stopped, None).unwrap());
    assert_eq!(implementing(&f), 2);
}

/// A resume and the drain's claim of a queued implementation ask for the
/// same slot. Whichever is first has it, and the other is held.
#[test]
fn a_direct_resume_and_the_drain_do_not_both_take_the_last_slot() {
    // The resume first.
    let f = fixture();
    let stopped = stopped_implementation(&f);
    for _ in 1..INDEPENDENT_IMPLEMENT_CAP {
        f.independent(SessionStatus::Running);
    }
    let queued = f.independent(SessionStatus::Queued);
    assert!(claim_direct_resume(&f.store, &stopped, None).unwrap());
    assert_eq!(f.drain(), Vec::<String>::new());
    assert_eq!(f.status(&queued.id), SessionStatus::Queued);
    assert_eq!(implementing(&f), INDEPENDENT_IMPLEMENT_CAP);

    // The drain first.
    let f = fixture();
    let stopped = stopped_implementation(&f);
    for _ in 1..INDEPENDENT_IMPLEMENT_CAP {
        f.independent(SessionStatus::Running);
    }
    let queued = f.independent(SessionStatus::Queued);
    assert_eq!(f.drain(), id_list(&[&queued]));
    assert_eq!(
        claim_direct_resume(&f.store, &stopped, None).unwrap_err(),
        independent_implement_cap_message()
    );
    assert_eq!(f.status(&stopped.id), SessionStatus::Cancelled);
    assert_eq!(implementing(&f), INDEPENDENT_IMPLEMENT_CAP);
}

/// Resumes that arrive together are held to the cap between them: the slot
/// check and the write are one step under the branch's launch lock.
#[test]
fn direct_resumes_at_once_are_held_to_the_cap_between_them() {
    use std::sync::Barrier;

    let f = fixture();
    let stopped: Vec<_> = (0..INDEPENDENT_IMPLEMENT_CAP * 3)
        .map(|_| stopped_implementation(&f))
        .collect();
    let barrier = Barrier::new(stopped.len());

    let outcomes: Vec<Result<bool, String>> = std::thread::scope(|scope| {
        let resumes: Vec<_> = stopped
            .iter()
            .map(|session| {
                let (store, barrier) = (&f.store, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    claim_direct_resume(store, session, None)
                })
            })
            .collect();
        resumes
            .into_iter()
            .map(|resume| resume.join().unwrap())
            .collect()
    });

    let claimed = outcomes.iter().filter(|o| **o == Ok(true)).count();
    let refused = outcomes
        .iter()
        .filter(|o| **o == Err(independent_implement_cap_message()))
        .count();
    assert_eq!(claimed, INDEPENDENT_IMPLEMENT_CAP, "{outcomes:?}");
    assert_eq!(refused, stopped.len() - INDEPENDENT_IMPLEMENT_CAP);
    assert_eq!(implementing(&f), INDEPENDENT_IMPLEMENT_CAP);
}

/// An implementation that is already running is told so, as any session
/// is, even when the slots are all taken (one of them by itself).
#[test]
fn a_direct_resume_of_a_running_implementation_is_not_a_cap_refusal() {
    let f = fixture();
    let running: Vec<_> = (0..INDEPENDENT_IMPLEMENT_CAP)
        .map(|_| f.independent(SessionStatus::Running))
        .collect();
    // The row as a caller read it before the session was started again.
    let mut read_while_stopped = f.session(&running[0].id);
    read_while_stopped.status = SessionStatus::Cancelled;

    assert_eq!(
        claim_direct_resume(&f.store, &read_while_stopped, None),
        Ok(false)
    );
    assert_eq!(implementing(&f), INDEPENDENT_IMPLEMENT_CAP);
}

/// Every session that works in the branch's own worktree is claimed as it
/// was before the cap reached this path: whatever the branch is doing,
/// however many implementations are running, and without the launch lock,
/// which this test holds while the claims are made.
#[test]
fn a_direct_resume_of_a_serial_session_is_unchanged() {
    let f = fixture();
    for _ in 0..INDEPENDENT_IMPLEMENT_CAP {
        f.independent(SessionStatus::Running);
    }
    f.serial_commit(SessionStatus::Running);
    f.serial_commit(SessionStatus::Queued);
    let stopped = |session: store::Session| {
        f.stop(&session.id);
        f.session(&session.id)
    };
    let serial = [
        stopped(f.serial_commit(SessionStatus::Running)),
        stopped(f.note(SessionStatus::Running)),
        stopped(f.review(SessionStatus::Running)),
        stopped(f.push(SessionStatus::Running)),
    ];

    let launch_lock = branch_session_launch_lock_for(&f.branch.id);
    let guard = launch_lock.lock().unwrap();
    let (done, claims) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let (store, sessions) = (&f.store, &serial);
        scope.spawn(move || {
            for session in sessions {
                // Twice: the second finds the row running.
                let first = claim_direct_resume(store, session, None);
                let second = claim_direct_resume(store, session, None);
                done.send((first, second)).unwrap();
            }
        });
        for session in &serial {
            let claim = claims
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("a serial session's resume does not wait for the launch lock");
            assert_eq!(claim, (Ok(true), Ok(false)), "{}", session.prompt);
            assert_eq!(f.status(&session.id), SessionStatus::Running);
        }
    });
    drop(guard);
}

// ── Other readers of "is this branch busy" ──────────────────────────────────

/// A push, a pull, a rebase and a paused session about to resume ask whether
/// the branch's worktree is in use. Implementations are not in it.
#[test]
fn branch_work_in_flight_ignores_implementations() {
    use crate::prs::{branch_work_in_flight, BranchWorkInFlight};

    let f = fixture();
    let in_flight = || branch_work_in_flight(&f.store, &f.branch.id).unwrap();
    assert_eq!(in_flight(), BranchWorkInFlight::None);

    let running = f.independent(SessionStatus::Running);
    for _ in 1..INDEPENDENT_IMPLEMENT_CAP {
        f.independent(SessionStatus::Running);
    }
    f.independent(SessionStatus::Queued);
    assert_eq!(in_flight(), BranchWorkInFlight::None);

    // Waiting to integrate, a session is queued for the worktree; and
    // integrating, it is at work there.
    f.park(&running.id);
    assert_eq!(in_flight(), BranchWorkInFlight::Queued);
    assert!(f
        .store
        .claim_independent_session_for_integration(&running.id)
        .unwrap());
    assert_eq!(in_flight(), BranchWorkInFlight::Running);
    f.land(&running.id);
    assert_eq!(in_flight(), BranchWorkInFlight::None);
}

#[test]
fn branch_work_in_flight_is_unchanged_for_serial_sessions() {
    use crate::prs::{branch_work_in_flight, BranchWorkInFlight};

    let f = fixture();
    let in_flight = || branch_work_in_flight(&f.store, &f.branch.id).unwrap();

    let queued = f.serial_commit(SessionStatus::Queued);
    assert_eq!(in_flight(), BranchWorkInFlight::Queued);
    assert_eq!(f.drain(), id_list(&[&queued]));
    assert_eq!(in_flight(), BranchWorkInFlight::Running);
    f.note(SessionStatus::Queued);
    assert_eq!(in_flight(), BranchWorkInFlight::Running);
    f.complete(&queued.id);
    assert_eq!(in_flight(), BranchWorkInFlight::Queued);
}
