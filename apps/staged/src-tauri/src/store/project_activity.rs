//! Per-project last activity: when a top-level session last finished in each
//! project.
//!
//! The frontend sorts projects by it ("Last updated") and falls back to the
//! project's own creation time, which it already has, for a project with no
//! row here.
//!
//! What counts:
//!
//! - **Top-level sessions only.** A session another session spawned
//!   (`parent_session_id` set: a repo session a project session started)
//!   never moves its project. Every other session that belongs to a project
//!   does: a commit, note or review session, a project session, and a pr,
//!   push or pull pipeline.
//! - **Sessions the read can place in a project.** There are two ways to a
//!   project, a branch (`sessions.branch_id`) and a project note
//!   (`project_notes.session_id`), and a session with neither is not
//!   counted whatever it is. That, and not a parent, is what leaves the
//!   Pikchr diagram sub-sessions out: they have no branch and write no
//!   project note. The newer ones record the session that asked for the
//!   diagram as their parent, but the older ones have no
//!   `parent_session_id` at all and read as top-level. So a Pikchr session
//!   that was given a `branch_id` would start to count, for those older
//!   rows at least.
//! - **A real end, success or failure.** That is what `sessions.finished_at`
//!   records (migration 0060, which states the rule and stamps the column
//!   from a trigger): the session became `completed` with no wake-up armed,
//!   or `error` for a reason other than `detached` or `app_quit`.
//! - **Not** a turn that ends with a wake-up armed, which is the session
//!   waiting on the sessions it started; a pause on a provider limit or a
//!   lost network; a `disconnected` remote turn; an app quit; or a session
//!   the user stopped (`cancelled`).
//! - **A wait that the wake-up service gives up on.** A session that ended
//!   its turn to wait and cannot be woken (it cannot be resumed, or its
//!   wake-up names nothing to wait on) has had its last turn. It counts
//!   from the moment the wake-up is removed
//!   (`Store::give_up_session_wakeup_armed_at`). A wait the user calls off
//!   ("Stop waiting") does not count, as a session the user stops does not.
//! - **A woken turn that ends before its wake-up is removed.** A delivered
//!   wake-up stays armed until the delivery removes it, so the turn it
//!   started can end with it still there and read as a turn that ends
//!   waiting. That removal is what counts it, from the time the turn ended
//!   (`Store::spend_session_wakeup_armed_at`).
//!
//! A Stop that lands after the turn's work is done is recorded as
//! `completed` (see `session_wakeups::evaluate::waiting_session_state`), and
//! so counts: the row cannot tell it from a finished turn.
//!
//! `finished_at` is the session's latest finish and outlives what happens to
//! the session next, so a project keeps its place while a finished session is
//! resumed for a follow-up, and moves when that turn finishes.
//!
//! Sessions from before the migration are the exception: it gave a finish
//! time to the latest finished top-level session of each branch and of each
//! project's own sessions, which is all this read can use, and to no other.
//!
//! Only the per-session time is stored. The per-project value is derived on
//! every read, so it follows a branch that moves to another project and
//! drops when a session is deleted, with nothing to reconcile.
//!
//! The read never opens a `sessions` row: it is answered from
//! `idx_sessions_finished`, which holds only the sessions with a finish
//! time, the top-level ones together. The frontend asks for it only while a sort uses
//! it.

use serde::Serialize;

use super::{Store, StoreError};

/// When a project last saw activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectActivity {
    pub project_id: String,
    /// When the project's most recent top-level session finished (see the
    /// module docs for what counts), in milliseconds since the epoch.
    pub last_activity_at: i64,
}

/// One row per project that has a finished top-level session, with the
/// latest `finished_at` across them.
///
/// A session reaches its project one of two ways, and each is a source:
///
/// - **Branch sessions** through `sessions.branch_id` and the branch's
///   current project, so they follow a branch that moves.
/// - **Project sessions**, which have no branch, through the project note
///   they write (`project_notes.session_id`).
///
/// Both sources are written `sessions CROSS JOIN …`, which holds SQLite to
/// that order: it walks the finished top-level sessions in
/// `idx_sessions_finished` and looks up each one's branch or project note.
/// The other order would look each session up by id and read its row,
/// prompt overflow chain included (see migration 0052). Each source says
/// `finished_at IS NOT NULL`, the index's own `WHERE`, which is what lets
/// SQLite use a partial index.
pub(super) const ACTIVITY_QUERY: &str = "
    SELECT project_id, MAX(at) FROM (
        SELECT b.project_id AS project_id, s.finished_at AS at
          FROM sessions s
         CROSS JOIN branches b ON b.id = s.branch_id
         WHERE s.finished_at IS NOT NULL AND s.parent_session_id IS NULL
           AND s.branch_id IS NOT NULL
        UNION ALL
        SELECT pn.project_id, s.finished_at
          FROM sessions s
         CROSS JOIN project_notes pn ON pn.session_id = s.id
         WHERE s.finished_at IS NOT NULL AND s.parent_session_id IS NULL
           AND s.branch_id IS NULL
    ) GROUP BY project_id";

impl Store {
    /// When each project's most recent top-level session finished, in no
    /// particular order. A project with no finished top-level session has no
    /// row. Read in one statement, so the sources agree.
    pub fn list_project_activity(&self) -> Result<Vec<ProjectActivity>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(ACTIVITY_QUERY)?;
        let rows = stmt.query_map([], |row| {
            Ok(ProjectActivity {
                project_id: row.get(0)?,
                last_activity_at: row.get(1)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

#[cfg(test)]
impl Store {
    /// The session's `finished_at`, which is not on the `Session` model.
    pub(crate) fn session_finished_at(&self, session_id: &str) -> Option<i64> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT finished_at FROM sessions WHERE id = ?1",
                rusqlite::params![session_id],
                |row| row.get(0),
            )
            .unwrap()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use rusqlite::params;

    use super::*;
    use crate::store::models::{
        Branch, CompletionReason, Note, Project, ProjectNote, ProjectRepo, Session, SessionStatus,
    };
    use crate::store::note_session_index_tests::scans;
    use crate::store::session_status_sql_tests::query_plan;
    use crate::store::{
        now_timestamp, BranchMove, RepoPlacement, SessionWakeup, SpentWakeup, WakeupArtifactKind,
        WakeupMode, WakeupTarget,
    };

    pub(in crate::store) struct Fixture {
        pub(in crate::store) store: Store,
        pub(in crate::store) project: Project,
        other: Project,
        repo: ProjectRepo,
        pub(in crate::store) branch: Branch,
    }

    /// A project with one branch on its own repo row, plus an empty second
    /// project to move things into. In memory, like every store test.
    pub(in crate::store) fn fixture() -> Fixture {
        let store = Store::in_memory().unwrap();
        let project = Project::named("checkout").with_primary_repo("acme/widgets");
        let other = Project::named("billing");
        store.create_project(&project).unwrap();
        store.create_project(&other).unwrap();
        let repo = ProjectRepo::new(&project.id, "acme/widgets", "feature", None).primary();
        store.create_project_repo(&repo).unwrap();
        let branch = Branch::new(&project.id, "feature", "origin/main").with_project_repo(&repo.id);
        store.create_branch(&branch).unwrap();
        Fixture {
            store,
            project,
            other,
            repo,
            branch,
        }
    }

    /// A running top-level session on the fixture's branch.
    pub(in crate::store) fn branch_session(f: &Fixture) -> Session {
        let session = Session::new_running("work", Path::new("/tmp")).with_branch(&f.branch.id);
        f.store.create_session(&session).unwrap();
        session
    }

    /// A running session on the fixture's branch that `parent` spawned, as
    /// `start_repo_session` creates one.
    pub(in crate::store) fn child_session(f: &Fixture, parent: &Session) -> Session {
        let session = Session::new_running("repo work", Path::new("/tmp"))
            .with_branch(&f.branch.id)
            .with_parent_session(&parent.id);
        f.store.create_session(&session).unwrap();
        session
    }

    /// A running top-level project session: no branch, and the project note
    /// it writes is what ties it to the project.
    pub(in crate::store) fn project_session(f: &Fixture) -> Session {
        let session = Session::new_running("plan", Path::new("/tmp"));
        f.store.create_session(&session).unwrap();
        let note = ProjectNote::new(&f.project.id, "", "").with_session(&session.id);
        f.store.create_project_note(&note).unwrap();
        session
    }

    /// End a running session's turn the way the runner does.
    pub(in crate::store) fn end(
        f: &Fixture,
        session: &Session,
        status: SessionStatus,
        reason: CompletionReason,
    ) {
        let ended = f
            .store
            .transition_from_running(&session.id, status, Some("why"), Some(&reason))
            .unwrap();
        assert!(ended, "the session was running");
    }

    pub(in crate::store) fn complete(f: &Fixture, session: &Session) {
        end(
            f,
            session,
            SessionStatus::Completed,
            CompletionReason::TurnComplete,
        );
    }

    fn fail(f: &Fixture, session: &Session) {
        end(f, session, SessionStatus::Error, CompletionReason::Crashed);
    }

    /// Arm a wake-up for `session` on `target`, as its
    /// `wake_when_repo_sessions_end` call does mid-turn.
    pub(in crate::store) fn arm_wakeup(f: &Fixture, session: &Session, target: &Session) {
        let wakeup = SessionWakeup {
            session_id: session.id.clone(),
            mode: WakeupMode::All,
            targets: vec![WakeupTarget {
                session_id: target.id.clone(),
                artifact_kind: WakeupArtifactKind::Note,
                artifact_id: "note-1".into(),
            }],
            check_in_at: None,
            created_at: now_timestamp(),
        };
        let arming = f
            .store
            .arm_session_wakeup_unless(&wakeup, |_| Ok(false))
            .unwrap();
        assert!(arming.armed);
    }

    pub(in crate::store) fn finished_at(f: &Fixture, session: &Session) -> Option<i64> {
        f.store.session_finished_at(&session.id)
    }

    /// Put the session's finish at a fixed time, far below the wall clock,
    /// so a later finish shows up as a changed value.
    pub(in crate::store) fn set_finished_at(f: &Fixture, session: &Session, at: i64) {
        let rows = f
            .store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE sessions SET finished_at = ?1 WHERE id = ?2",
                params![at, session.id],
            )
            .unwrap();
        assert_eq!(rows, 1);
    }

    /// A top-level session on the fixture's branch that finished at `at`.
    fn finished_branch_session(f: &Fixture, at: i64) -> Session {
        let session = branch_session(f);
        complete(f, &session);
        set_finished_at(f, &session, at);
        session
    }

    pub(in crate::store) fn activity(store: &Store) -> BTreeMap<String, i64> {
        let rows = store.list_project_activity().unwrap();
        let count = rows.len();
        let map: BTreeMap<String, i64> = rows
            .into_iter()
            .map(|row| (row.project_id, row.last_activity_at))
            .collect();
        assert_eq!(map.len(), count, "one row per project");
        map
    }

    /// The whole result, when only the fixture's first project has activity.
    pub(in crate::store) fn only(f: &Fixture, at: i64) -> BTreeMap<String, i64> {
        BTreeMap::from([(f.project.id.clone(), at)])
    }

    /// Checks the project's activity is the time the session's row says its
    /// status was last written, and that this is no earlier than `before`.
    pub(in crate::store) fn assert_finished_since(
        f: &Fixture,
        session: &Session,
        before: i64,
        what: &str,
    ) {
        let row = f.store.get_session(&session.id).unwrap().unwrap();
        assert!(row.updated_at >= before, "{what}");
        assert_eq!(finished_at(f, session), Some(row.updated_at), "{what}");
        assert_eq!(activity(&f.store), only(f, row.updated_at), "{what}");
    }

    #[test]
    fn a_top_level_session_that_succeeds_counts() {
        let f = fixture();
        let session = branch_session(&f);
        assert_eq!(activity(&f.store), BTreeMap::new(), "still running");

        let before = now_timestamp();
        complete(&f, &session);
        assert_finished_since(&f, &session, before, "completed");
    }

    #[test]
    fn a_top_level_session_that_fails_counts() {
        for reason in [
            CompletionReason::Crashed,
            CompletionReason::RemoteAgentLost,
            CompletionReason::Unknown,
        ] {
            let f = fixture();
            let session = branch_session(&f);
            let before = now_timestamp();
            end(&f, &session, SessionStatus::Error, reason.clone());
            assert_finished_since(&f, &session, before, reason.as_str());
        }
    }

    #[test]
    fn a_project_session_counts_for_the_project_its_note_is_in() {
        let f = fixture();
        let session = project_session(&f);
        assert_eq!(activity(&f.store), BTreeMap::new(), "still running");

        let before = now_timestamp();
        complete(&f, &session);
        assert_finished_since(&f, &session, before, "completed");
    }

    #[test]
    fn a_child_session_finishing_changes_nothing() {
        // The parent ends its turn waiting on the child; the child then
        // succeeds, and a second one fails. Neither moves the project.
        let f = fixture();
        let parent = project_session(&f);
        let child = child_session(&f, &parent);
        let failing = child_session(&f, &parent);
        arm_wakeup(&f, &parent, &child);
        complete(&f, &parent);

        complete(&f, &child);
        fail(&f, &failing);

        // The children did finish. They are left out for having a parent.
        assert!(finished_at(&f, &child).is_some());
        assert!(finished_at(&f, &failing).is_some());
        assert_eq!(activity(&f.store), BTreeMap::new());
    }

    #[test]
    fn a_child_session_finishing_leaves_an_earlier_finish_as_it_was() {
        let f = fixture();
        finished_branch_session(&f, 100);
        let parent = project_session(&f);
        let child = child_session(&f, &parent);

        complete(&f, &child);

        assert_eq!(activity(&f.store), only(&f, 100));
    }

    #[test]
    fn a_turn_that_ends_waiting_on_child_sessions_changes_nothing() {
        let f = fixture();
        let parent = project_session(&f);
        let child = child_session(&f, &parent);
        arm_wakeup(&f, &parent, &child);

        // The turn ends `completed`, like any other, with the wake-up armed.
        complete(&f, &parent);
        assert_eq!(finished_at(&f, &parent), None);
        assert_eq!(activity(&f.store), BTreeMap::new());

        // The child ends, and the wake-up is delivered: the parent is
        // claimed as running, then its wake-up row is removed.
        complete(&f, &child);
        let armed_at = f
            .store
            .session_wakeup_snapshot(&parent.id)
            .unwrap()
            .unwrap()
            .wakeup
            .created_at;
        assert!(f
            .store
            .transition_to_running_for_wakeup(&parent.id, None, armed_at, |_| true)
            .unwrap());
        assert_eq!(
            f.store
                .spend_session_wakeup_armed_at(&parent.id, armed_at)
                .unwrap(),
            SpentWakeup::Removed
        );
        assert_eq!(activity(&f.store), BTreeMap::new(), "woken, and running");

        // The turn it was woken for ends with nothing left to wait on.
        let before = now_timestamp();
        complete(&f, &parent);
        assert_finished_since(&f, &parent, before, "finished after the wake-up");
    }

    #[test]
    fn a_wait_the_user_calls_off_changes_nothing() {
        // "Stop waiting" removes the wake-up from a session that ended its
        // turn to wait. That turn stays unfinished.
        let f = fixture();
        let parent = project_session(&f);
        let child = child_session(&f, &parent);
        arm_wakeup(&f, &parent, &child);
        complete(&f, &parent);

        assert!(f.store.delete_session_wakeup(&parent.id).unwrap());

        assert_eq!(activity(&f.store), BTreeMap::new());
    }

    #[test]
    fn a_session_that_fails_while_a_wake_up_is_armed_counts() {
        // A failure is an end whatever the session was waiting on.
        let f = fixture();
        let parent = project_session(&f);
        let child = child_session(&f, &parent);
        arm_wakeup(&f, &parent, &child);

        let before = now_timestamp();
        fail(&f, &parent);
        assert_finished_since(&f, &parent, before, "failed");
    }

    #[test]
    fn a_pause_changes_nothing() {
        // A provider limit and a lost network both park the session as
        // `paused`, to be resumed.
        for kind in ["usage", "network"] {
            let f = fixture();
            let session = branch_session(&f);
            assert!(f
                .store
                .transition_running_to_rate_limited(&session.id, Some("limited"), None, Some(kind))
                .unwrap());

            assert_eq!(finished_at(&f, &session), None, "{kind}");
            assert_eq!(activity(&f.store), BTreeMap::new(), "{kind}");
        }
    }

    #[test]
    fn a_session_that_has_not_ended_changes_nothing() {
        // Queued, running, and a remote turn Staged lost its connection to.
        let f = fixture();
        let queued = Session::new_queued("later").with_branch(&f.branch.id);
        f.store.create_session(&queued).unwrap();
        branch_session(&f);
        let disconnected = branch_session(&f);
        f.store
            .transition_from_running(&disconnected.id, SessionStatus::Disconnected, None, None)
            .unwrap();

        assert_eq!(activity(&f.store), BTreeMap::new());
    }

    #[test]
    fn a_session_the_user_stops_changes_nothing() {
        for reason in [
            CompletionReason::Interrupted,
            CompletionReason::ProjectSessionInterrupted,
        ] {
            let f = fixture();
            let session = branch_session(&f);
            end(&f, &session, SessionStatus::Cancelled, reason.clone());

            assert_eq!(finished_at(&f, &session), None, "{}", reason.as_str());
            assert_eq!(activity(&f.store), BTreeMap::new(), "{}", reason.as_str());
        }
    }

    #[test]
    fn an_app_quit_changes_nothing() {
        // Staged closing under a session ends it as `cancelled` or `error`,
        // and launch resume offers to restart it.
        for status in [SessionStatus::Cancelled, SessionStatus::Error] {
            let f = fixture();
            let session = branch_session(&f);
            end(&f, &session, status.clone(), CompletionReason::AppQuit);

            assert_eq!(activity(&f.store), BTreeMap::new(), "{}", status.as_str());
        }
    }

    #[test]
    fn a_detached_claim_changes_nothing_until_it_settles() {
        // `error`/`detached` is the dead-owner sweep's claim on a remote
        // session it is still collecting, not an outcome.
        for settled in [SessionStatus::Completed, SessionStatus::Error] {
            let f = fixture();
            let session = branch_session(&f);
            end(
                &f,
                &session,
                SessionStatus::Error,
                CompletionReason::Detached,
            );
            assert_eq!(activity(&f.store), BTreeMap::new(), "claimed");

            let before = now_timestamp();
            let reason = if settled == SessionStatus::Completed {
                CompletionReason::TurnComplete
            } else {
                CompletionReason::RemoteAgentLost
            };
            assert!(f
                .store
                .finish_detached_recovery(&session.id, settled.clone(), Some("why"), Some(&reason))
                .unwrap());
            assert_finished_since(&f, &session, before, settled.as_str());
        }
    }

    #[test]
    fn a_finish_outlives_a_resume_a_pause_and_a_stop() {
        let f = fixture();
        let session = finished_branch_session(&f, 100);

        // A follow-up resumes the session: the project keeps its place while
        // the turn runs.
        assert!(f.store.transition_to_running(&session.id).unwrap());
        assert_eq!(activity(&f.store), only(&f, 100), "resumed");

        assert!(f
            .store
            .transition_running_to_rate_limited(&session.id, None, None, None)
            .unwrap());
        assert_eq!(activity(&f.store), only(&f, 100), "paused");

        assert!(f.store.transition_to_running(&session.id).unwrap());
        end(
            &f,
            &session,
            SessionStatus::Cancelled,
            CompletionReason::Interrupted,
        );
        assert_eq!(activity(&f.store), only(&f, 100), "stopped");

        // Finishing again is what moves it.
        assert!(f.store.transition_to_running(&session.id).unwrap());
        let before = now_timestamp();
        complete(&f, &session);
        assert_finished_since(&f, &session, before, "finished again");
    }

    #[test]
    fn a_write_that_leaves_a_finished_session_finished_changes_nothing() {
        // Its reason is corrected, a title arrives late, its completion
        // effects are recorded: each restamps `updated_at`, and none is a
        // finish.
        let f = fixture();
        let session = finished_branch_session(&f, 100);

        f.store
            .update_session_status(
                &session.id,
                SessionStatus::Completed,
                None,
                Some(&CompletionReason::HoldStopped),
            )
            .unwrap();
        f.store
            .update_session_acp_title(&session.id, Some("A title"))
            .unwrap();
        f.store.mark_completion_effects_ran(&session.id).unwrap();

        assert_eq!(activity(&f.store), only(&f, 100));
    }

    #[test]
    fn takes_the_latest_finish_across_a_projects_sessions() {
        let f = fixture();
        finished_branch_session(&f, 300);
        finished_branch_session(&f, 900);
        let planner = project_session(&f);
        complete(&f, &planner);
        set_finished_at(&f, &planner, 500);
        assert_eq!(activity(&f.store), only(&f, 900));

        // And a project session can be the latest.
        set_finished_at(&f, &planner, 950);
        assert_eq!(activity(&f.store), only(&f, 950));
    }

    #[test]
    fn a_project_with_no_finished_session_has_no_row() {
        // Notes the user wrote and a session still running are not finished
        // sessions. With no row, the frontend sorts the project by its
        // creation time.
        let f = fixture();
        f.store
            .create_note(&Note::new(&f.branch.id, "Research", "body"))
            .unwrap();
        f.store
            .create_project_note(&ProjectNote::new(&f.project.id, "Plan", "body"))
            .unwrap();
        branch_session(&f);

        assert_eq!(activity(&f.store), BTreeMap::new());
    }

    #[test]
    fn branch_sessions_follow_a_moved_branch() {
        let f = fixture();
        finished_branch_session(&f, 400);
        let planner = project_session(&f);
        complete(&f, &planner);
        set_finished_at(&f, &planner, 100);
        assert_eq!(activity(&f.store), only(&f, 400));

        f.store
            .move_branch_to_project(&BranchMove {
                branch_id: f.branch.id.clone(),
                source_project_id: f.project.id.clone(),
                target_project_id: f.other.id.clone(),
                repo: RepoPlacement::Reparent {
                    repo_id: f.repo.id.clone(),
                },
                workdir: None,
            })
            .unwrap();

        // The branch's session went with it, at the time it finished: the
        // move rewrites the session row and is not a finish. The project
        // session belongs to the project and stays.
        assert_eq!(
            activity(&f.store),
            BTreeMap::from([(f.project.id.clone(), 100), (f.other.id.clone(), 400)])
        );
    }

    #[test]
    fn deleting_the_latest_session_lowers_the_value() {
        let f = fixture();
        let older = finished_branch_session(&f, 200);
        let newest = finished_branch_session(&f, 300);
        assert_eq!(activity(&f.store), only(&f, 300));

        f.store.delete_session(&newest.id).unwrap();
        assert_eq!(activity(&f.store), only(&f, 200));

        // With its last finished session gone the project drops out.
        f.store.delete_session(&older.id).unwrap();
        assert_eq!(activity(&f.store), BTreeMap::new());
    }

    #[test]
    fn deleting_a_session_that_is_waiting_removes_its_wake_up() {
        // The wake-up row goes by cascade, with the session's row already
        // gone.
        let f = fixture();
        let parent = project_session(&f);
        let child = child_session(&f, &parent);
        arm_wakeup(&f, &parent, &child);
        complete(&f, &parent);

        f.store.delete_session(&parent.id).unwrap();

        assert!(f
            .store
            .session_wakeup_snapshot(&parent.id)
            .unwrap()
            .is_none());
        assert_eq!(activity(&f.store), BTreeMap::new());
    }

    #[test]
    fn the_read_is_answered_from_the_finished_sessions_index() {
        // Both sources search the partial index for the top-level sessions
        // and never open a `sessions` row, which would follow each prompt's
        // overflow chain.
        let f = fixture();
        let conn = f.store.conn.lock().unwrap();
        let plan = query_plan(&conn, ACTIVITY_QUERY, &[]);

        assert!(!scans(&plan, "s"), "{plan}");
        assert!(!plan.contains("AUTOMATIC"), "{plan}");
        let by_index = plan
            .lines()
            .filter(|line| {
                line.contains(
                    "SEARCH s USING COVERING INDEX idx_sessions_finished (parent_session_id=?",
                )
            })
            .count();
        assert_eq!(by_index, 2, "{plan}");
        assert!(
            plan.contains("SEARCH pn USING INDEX idx_project_notes_session (session_id=?)"),
            "{plan}"
        );
    }

    #[test]
    fn serializes_camel_case_for_the_frontend() {
        let value = serde_json::to_value(ProjectActivity {
            project_id: "p1".into(),
            last_activity_at: 7,
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({ "projectId": "p1", "lastActivityAt": 7 })
        );
    }
}
