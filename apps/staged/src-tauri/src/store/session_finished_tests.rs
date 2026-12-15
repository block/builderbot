//! When a session counts as finished (`sessions.finished_at`, migration
//! 0060): the rule itself, held to one table of every status and reason.
//!
//! What a wake-up going away does to it is in
//! `session_finished_wakeup_tests`, and the reads built on the column are
//! tested beside them (`project_activity`), whose fixture this uses.

use std::collections::BTreeSet;
use std::path::Path;

use rusqlite::Connection;

use super::migration_tests::{cleanup_db, temp_db_path};
use super::models::{Branch, CompletionReason, Project, ProjectNote, Session, SessionStatus};
use super::project_activity::tests::{
    arm_wakeup, branch_session, finished_at, fixture, set_finished_at,
};
use super::{now_timestamp, SessionWakeup, Store, WakeupArtifactKind, WakeupMode, WakeupTarget};
use crate::session_wakeups::evaluate::{waiting_session_state, WaitingSession};

// =============================================================================
// The rule, for every status and reason
// =============================================================================

/// Declare a decision for every variant of an enum, and the list of the
/// variants it was made for, from one list of arms.
///
/// `fn $decide` is a `match` on those arms with no catch-all, so a new
/// variant does not compile until it has an arm. `fn $every` is the left
/// side of the same arms, so a variant that has an arm is in the list, and
/// there is no second place to add it. The tests below walk the lists, and
/// that is what puts a new variant in front of migration 0060's SQL.
macro_rules! decided_for_every {
    (
        $(#[$decide_doc:meta])*
        fn $decide:ident($Enum:ident) -> $Decision:ty;
        $(#[$every_doc:meta])*
        fn $every:ident;
        $($variant:ident => $decision:expr,)+
    ) => {
        $(#[$decide_doc])*
        fn $decide(value: &$Enum) -> $Decision {
            match value {
                $($Enum::$variant => $decision,)+
            }
        }

        $(#[$every_doc])*
        fn $every() -> Vec<$Enum> {
            vec![$($Enum::$variant,)+]
        }
    };
}

/// What a status says about whether its session has reached a real end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ends {
    /// Not an end, whatever the reason.
    Never,
    /// An end, whatever the reason.
    Always,
    /// An end or not by its reason ([`failure_ends_the_session`]).
    ByReason,
}

decided_for_every! {
    /// What `status` says about its session having ended: the first half of
    /// the table migration 0060's SQL is held to.
    ///
    /// A new status does not compile here until someone has decided whether
    /// it is a real end. Deciding other than [`Ends::Never`] for one takes a
    /// migration that recreates `trg_stamp_session_finished_at`, which is
    /// what the tests below then ask for by failing.
    fn status_ends_the_session(SessionStatus) -> Ends;
    /// Every status: the ones decided above, and so all of them.
    fn statuses;
    Queued => Ends::Never,
    Running => Ends::Never,
    Disconnected => Ends::Never,
    Paused => Ends::Never,
    // The user, or a parent project session, stopped it.
    Cancelled => Ends::Never,
    // Whatever the reason: `hold_stopped` and `held_until_cap` are how a
    // turn with background work ends, and a Stop that lands late leaves
    // `turn_complete`.
    Completed => Ends::Always,
    Error => Ends::ByReason,
}

decided_for_every! {
    /// Whether a session that is `error` for `reason` has reached a real
    /// end: the second half of the table.
    ///
    /// A new reason does not compile here until someone has decided. Two
    /// failures are not ends: a claim that settles later, and a quit that
    /// launch resume offers to undo. Deciding `false` for a new one takes a
    /// migration that recreates `trg_stamp_session_finished_at`, which is
    /// what the tests below then ask for by failing.
    fn failure_ends_the_session(CompletionReason) -> bool;
    /// Every reason: the ones decided above, and so all of them.
    fn reasons;
    TurnComplete => true,
    HeldUntilCap => true,
    HoldStopped => true,
    Interrupted => true,
    ProjectSessionInterrupted => true,
    Crashed => true,
    RemoteAgentLost => true,
    RateLimited => true,
    AppQuit => false,
    Detached => false,
    Unknown => true,
}

/// Whether a session whose row reads `status` and `reason` is finished,
/// before its wake-up is asked about: the table migration 0060's SQL is
/// held to. A failure with no reason recorded is an end.
fn ends_the_session(status: &SessionStatus, reason: Option<&CompletionReason>) -> bool {
    match status_ends_the_session(status) {
        Ends::Never => false,
        Ends::Always => true,
        Ends::ByReason => match reason {
            Some(reason) => failure_ends_the_session(reason),
            None => true,
        },
    }
}

/// [`ends_the_session`], with the one thing the row does not say: a
/// `completed` session with a wake-up armed is waiting, not finished. A
/// failure is an end whatever the session was waiting on.
fn finished(status: &SessionStatus, reason: Option<&CompletionReason>, waiting: bool) -> bool {
    ends_the_session(status, reason) && !(waiting && *status == SessionStatus::Completed)
}

/// One state a session row can be in, as the rule sees it.
#[derive(Debug, Clone)]
struct State {
    status: SessionStatus,
    reason: Option<CompletionReason>,
    /// Whether a wake-up is armed for the session.
    waiting: bool,
}

impl State {
    fn finished(&self) -> bool {
        finished(&self.status, self.reason.as_ref(), self.waiting)
    }

    fn name(&self) -> String {
        format!(
            "{}/{}{}",
            self.status.as_str(),
            self.reason.as_ref().map_or("no reason", |r| r.as_str()),
            if self.waiting { ", waiting" } else { "" }
        )
    }
}

/// Every status with every reason and with none, each with and without a
/// wake-up armed. Most of these no writer produces (a `queued` row has no
/// reason); the SQL is asked about all of them, since it would answer.
fn every_state() -> Vec<State> {
    let mut states = Vec::new();
    for status in statuses() {
        for reason in std::iter::once(None).chain(reasons().into_iter().map(Some)) {
            for waiting in [false, true] {
                states.push(State {
                    status: status.clone(),
                    reason: reason.clone(),
                    waiting,
                });
            }
        }
    }
    states
}

/// Write `state` to the session's row through the store's unguarded status
/// writer, which names both columns the trigger watches.
fn write(store: &Store, session: &Session, state: &State) {
    store
        .update_session_status(
            &session.id,
            state.status.clone(),
            Some("why"),
            state.reason.as_ref(),
        )
        .unwrap();
}

/// The walk is every status with every reason and with none, with and
/// without a wake-up, each once. Which statuses and reasons those are is not
/// this test's to say: the lists are the arms of the exhaustive matches
/// (`decided_for_every!`), and cannot fall behind the enums.
#[test]
fn the_walk_asks_about_each_status_and_reason_once() {
    let statuses: BTreeSet<&str> = statuses().iter().map(SessionStatus::as_str).collect();
    assert_eq!(statuses.len(), self::statuses().len(), "a status twice");
    let reasons: BTreeSet<&str> = reasons().iter().map(CompletionReason::as_str).collect();
    assert_eq!(reasons.len(), self::reasons().len(), "a reason twice");

    let names: BTreeSet<String> = every_state().iter().map(State::name).collect();
    assert_eq!(names.len(), every_state().len());
    assert_eq!(names.len(), statuses.len() * (reasons.len() + 1) * 2);
}

/// The trigger's test of the row a status write leaves: from `running`,
/// which is not finished, a write stamps the session exactly when the state
/// it writes is finished.
#[test]
fn finished_rule_is_decided_for_every_status_and_reason() {
    let f = fixture();
    let target = branch_session(&f);
    for state in every_state() {
        let session = branch_session(&f);
        if state.waiting {
            arm_wakeup(&f, &session, &target);
        }

        write(&f.store, &session, &state);

        let written_at = f
            .store
            .get_session(&session.id)
            .unwrap()
            .unwrap()
            .updated_at;
        let expected = state.finished().then_some(written_at);
        assert_eq!(finished_at(&f, &session), expected, "{}", state.name());
    }
}

/// The trigger's test of the row a status write finds: a write that leaves
/// the session finished moves the time exactly when the state it found was
/// not finished.
#[test]
fn a_finish_is_stamped_only_from_a_state_that_is_not_finished() {
    let f = fixture();
    let target = branch_session(&f);
    let failure = State {
        status: SessionStatus::Error,
        reason: Some(CompletionReason::Crashed),
        waiting: false,
    };
    assert!(failure.finished());
    for state in every_state() {
        let session = branch_session(&f);
        if state.waiting {
            arm_wakeup(&f, &session, &target);
        }
        write(&f.store, &session, &state);
        set_finished_at(&f, &session, 100);

        // A failure is finished with or without the wake-up.
        write(&f.store, &session, &failure);

        let moved = finished_at(&f, &session) != Some(100);
        assert_eq!(moved, !state.finished(), "{}", state.name());
    }
}

/// The backfill's two statements of the rule: a store from the build before
/// the migration, holding one branch session and one project session in
/// every state, each the only session of its branch or project. Opening it
/// gives a finish time to exactly the finished ones.
#[test]
fn the_backfill_decides_every_status_and_reason_as_the_trigger_does() {
    let path = temp_db_path("session-finished-every-state");
    let store = Store::new(&path).unwrap();
    let states = every_state();
    let mut branch_sessions = Vec::new();
    let mut project_sessions = Vec::new();
    for (n, state) in states.iter().enumerate() {
        let project = Project::new(&format!("test-owner/repo-{n}"));
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();

        let on_branch = Session::new_running("work", Path::new("/tmp")).with_branch(&branch.id);
        store.create_session(&on_branch).unwrap();
        // In a project of its own, so that the branch session is the only
        // one of its group and this one the only one of its own.
        let planning = Project::new(&format!("test-owner/planning-{n}"));
        store.create_project(&planning).unwrap();
        let of_project = Session::new_running("plan", Path::new("/tmp"));
        store.create_session(&of_project).unwrap();
        store
            .create_project_note(
                &ProjectNote::new(&planning.id, "", "").with_session(&of_project.id),
            )
            .unwrap();

        for session in [&on_branch, &of_project] {
            if state.waiting {
                store
                    .arm_session_wakeup_unless(
                        &SessionWakeup {
                            session_id: session.id.clone(),
                            mode: WakeupMode::All,
                            targets: vec![WakeupTarget {
                                session_id: "a-repo-session".into(),
                                artifact_kind: WakeupArtifactKind::Note,
                                artifact_id: "note-1".into(),
                            }],
                            check_in_at: None,
                            created_at: now_timestamp(),
                        },
                        |_| Ok(false),
                    )
                    .unwrap();
            }
            write(&store, session, state);
        }
        branch_sessions.push(on_branch);
        project_sessions.push(of_project);
    }
    drop(store);

    // Put the file back to what the previous build left: schema 59 and no
    // finish times.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TRIGGER trg_stamp_session_finished_at;
         DROP INDEX idx_sessions_finished;
         ALTER TABLE sessions DROP COLUMN finished_at;
         ALTER TABLE branches DROP COLUMN head_repo;
         PRAGMA user_version = 59;",
    )
    .unwrap();
    drop(conn);

    let store = Store::new(&path).unwrap();
    for (n, state) in states.iter().enumerate() {
        for (source, session) in [
            ("branch", &branch_sessions[n]),
            ("project", &project_sessions[n]),
        ] {
            let written_at = store.get_session(&session.id).unwrap().unwrap().updated_at;
            assert_eq!(
                store.session_finished_at(&session.id),
                state.finished().then_some(written_at),
                "{source} session, {}",
                state.name()
            );
        }
    }
    drop(store);
    cleanup_db(&path);
}

/// The wake-up service reads a failed session's row with a rule of its own
/// (`waiting_session_state`): a failure it takes the wake-up away for is one
/// that is recorded as a finish, and one it waits out (`detached`,
/// `app_quit`) is not. The two are stated apart, in SQL and in Rust, and
/// have to move together.
#[test]
fn a_failure_is_a_finish_exactly_when_the_wake_up_service_reads_it_as_one() {
    for reason in std::iter::once(None).chain(reasons().into_iter().map(Some)) {
        let mut row = Session::new_running("work", Path::new("/tmp"));
        row.status = SessionStatus::Error;
        row.completion_reason = reason.clone();

        assert_eq!(
            waiting_session_state(&row) == WaitingSession::Stopped,
            ends_the_session(&SessionStatus::Error, reason.as_ref()),
            "{reason:?}"
        );
    }
}
