//! The in-flight sessions another session spawned: the repo sessions a
//! project session started and has not seen end.
//!
//! Read for the badges under a project session's row, for one parent
//! ([`Store::list_active_child_sessions`]) or for every parent a project
//! shows at once ([`Store::list_active_child_sessions_by_parent`]). Both
//! run the same statement, so a badge reads the same whichever asked.

use std::collections::HashMap;

use rusqlite::{params_from_iter, Connection};

use super::id_lists::{distinct, placeholders, IDS_PER_STATEMENT};
use super::{Store, StoreError};

/// An in-flight session spawned by another session: the branch it works on
/// and the title the branch timeline would give it. `status` is `"queued"`,
/// `"running"`, `"disconnected"` or `"paused"`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildSessionInfo {
    pub session_id: String,
    /// One of `"commit"`, `"note"`, `"review"`.
    pub session_type: String,
    /// `"queued"`, `"running"`, `"disconnected"` or `"paused"`: the statuses
    /// the query returns, which are the ones a session has not ended in.
    pub status: String,
    /// The child's title as the branch timeline would show it, resolved by
    /// the same rules ([`super::pending_commit_subject`],
    /// [`super::review_title`], a note's stored title): the start of the prompt
    /// until the agent pushes an ACP title. `None` only for a review with no
    /// stored title and no ACP title yet.
    pub title: Option<String>,
    pub branch_id: String,
}

impl Store {
    /// List the in-flight sessions spawned by `parent_session_id` — queued,
    /// running, disconnected with a remote turn possibly still going, or
    /// paused — oldest first, projected to the repo they are working in.
    ///
    /// Children are found through their artifact (commit / note / review)
    /// rather than `sessions.branch_id`. Both are stamped on the queued row
    /// now, but the artifact join is what resolves the child's kind, so it is
    /// also the branch link — one join, one source of truth for the badge. A
    /// `child_note` (a note carrying `parent_project_note_id`) reports as a
    /// plain `"note"` here — the badge only needs to say what kind of work is
    /// in flight and where. There is deliberately no visibility filter: a
    /// hidden child note is as much a dependency of the parent as a visible
    /// one.
    ///
    /// Queued children are included. The branch queue runs one session per
    /// branch at a time, so an agent that fires several `start_repo_session`
    /// calls at one repo has all but one of them waiting — a queued child is
    /// still work the parent depends on, and dropping it made those
    /// dependencies invisible. `status` tells the caller which is which.
    ///
    /// Paused children are included for the same reason. A session parked by
    /// a rate limit or a lost network has not ended: it resumes by itself or
    /// waits for a manual resume, and a wake-up armed on it does not fire
    /// until it does (`session_wakeups::evaluate::target_ended`). Without it
    /// a parent waiting on one paused child would show nothing in flight.
    ///
    /// Each child yields exactly one row even if it somehow acquires several
    /// artifacts: callers key UI elements by `session_id`, so a duplicate
    /// here would throw in Svelte's keyed `{#each}`.
    ///
    /// `created_at` is only millisecond-precision, and an agent can fire
    /// several `start_repo_session` calls inside one millisecond, so `rowid`
    /// breaks the tie — otherwise badges for concurrent children could swap
    /// positions from one refresh to the next.
    pub fn list_active_child_sessions(
        &self,
        parent_session_id: &str,
    ) -> Result<Vec<ChildSessionInfo>, StoreError> {
        let conn = self.read_conn();
        let children = read_active_children(&conn, &[parent_session_id])?;
        Ok(children.into_iter().map(|(_, child)| child).collect())
    }

    /// [`Self::list_active_child_sessions`] for each of `parent_session_ids`,
    /// keyed by parent, all from one reader and one snapshot. A parent with
    /// no child in flight has no entry; each list is in the order the
    /// one-parent read gives.
    ///
    /// A project's notes list asks about every session it shows. One read
    /// per session was one reader checkout per row; here the parents share
    /// a reader and a statement.
    ///
    /// An id given twice is read once.
    pub fn list_active_child_sessions_by_parent(
        &self,
        parent_session_ids: &[String],
    ) -> Result<HashMap<String, Vec<ChildSessionInfo>>, StoreError> {
        let parents = distinct(parent_session_ids);
        let mut by_parent: HashMap<String, Vec<ChildSessionInfo>> = HashMap::new();
        if parents.is_empty() {
            return Ok(by_parent);
        }
        let conn = self.read_conn();
        for parents in parents.chunks(IDS_PER_STATEMENT) {
            // In start order across the parents, so in start order within
            // each as well.
            for (parent, child) in read_active_children(&conn, parents)? {
                by_parent.entry(parent).or_default().push(child);
            }
        }
        Ok(by_parent)
    }

    /// The ids of the repo sessions `parent_session_id` started that have
    /// not ended — queued, running, disconnected or paused — for a Stop of
    /// the parent to cancel. The queued ones come first, then oldest first.
    ///
    /// Not the badge read above: that one is for showing a child and drops
    /// a session with no artifact left to title it by. A session whose
    /// artifact was deleted without it is still running, so a repo session
    /// is told here by its row as well, by the branch
    /// `start_repo_session` stamps on it. A row from before that stamp is
    /// found through its artifact, as the badge finds it. A Pikchr diagram
    /// sub-session has the same parent link and neither a branch nor an
    /// artifact: it belongs to the tool call that is drawing it, and ends
    /// with that.
    ///
    /// An independent commit session waiting to land its commits is
    /// `queued` (in the `awaiting_integration` phase), and one landing them
    /// is `running`, so the four statuses cover every phase of one.
    ///
    /// Queued first because cancelling a running session frees its branch
    /// for the next queued one: a child cancelled before the queue moves is
    /// never started only to be stopped.
    pub fn list_unended_repo_child_session_ids(
        &self,
        parent_session_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(unended_repo_children_sql())?;
        let ids = stmt
            .query_map([parent_session_id], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(ids)
    }
}

/// [`Store::list_unended_repo_child_session_ids`]. `?1` is the parent.
///
/// The parent's rows come from `idx_sessions_parent` (migration 0036), and
/// each one's artifact, where its row carries no branch, from the
/// `session_id` index of its table.
pub(super) fn unended_repo_children_sql() -> &'static str {
    "SELECT s.id
     FROM sessions s
     WHERE s.parent_session_id = ?1
       AND s.status IN ('queued', 'running', 'disconnected', 'paused')
       AND (s.branch_id IS NOT NULL
            OR EXISTS (SELECT 1 FROM commits c WHERE c.session_id = s.id)
            OR EXISTS (SELECT 1 FROM notes n WHERE n.session_id = s.id)
            OR EXISTS (SELECT 1 FROM reviews r WHERE r.session_id = s.id))
     ORDER BY (s.status = 'queued') DESC, s.created_at ASC, s.rowid ASC"
}

/// The statement behind both reads, for `parents` parent ids: the in-flight
/// children of those parents, each with its parent's id, oldest first.
///
/// Each child's artifact is found through an index on its table's
/// `session_id`: `idx_commits_session` and `idx_reviews_session` (migration
/// 0059) and `idx_notes_session` (0056). Before `commits` and `reviews` had
/// theirs, SQLite read both tables and built an index over each, in memory,
/// every time the statement found a child. The plans, for one parent and
/// for many, are pinned in `artifact_session_index_tests.rs`; the text is
/// built here so that the tests ask SQLite about what the store runs.
pub(super) fn active_children_sql(parents: usize) -> String {
    format!(
        "SELECT s.id,
                CASE WHEN c.session_id IS NOT NULL THEN 'commit'
                     WHEN n.session_id IS NOT NULL THEN 'note'
                     ELSE 'review' END AS session_type,
                s.status,
                s.prompt,
                s.acp_title,
                n.title AS note_title,
                r.title AS review_title,
                b.id AS branch_id,
                s.parent_session_id
         FROM sessions s
         LEFT JOIN commits c ON c.session_id = s.id
         LEFT JOIN notes n ON n.session_id = s.id
         LEFT JOIN reviews r ON r.session_id = s.id
         JOIN branches b ON b.id = COALESCE(c.branch_id, n.branch_id, r.branch_id)
         WHERE s.parent_session_id IN ({})
           AND s.status IN ('queued', 'running', 'disconnected', 'paused')
         GROUP BY s.id
         ORDER BY s.created_at ASC, s.rowid ASC",
        placeholders(parents)
    )
}

/// The in-flight children of `parents`, each with its parent's id, oldest
/// first. At most [`IDS_PER_STATEMENT`] parents.
fn read_active_children(
    conn: &Connection,
    parents: &[&str],
) -> Result<Vec<(String, ChildSessionInfo)>, StoreError> {
    let mut stmt = conn.prepare(&active_children_sql(parents.len()))?;
    let children = stmt
        .query_map(params_from_iter(parents.iter()), |row| {
            let session_type: String = row.get(1)?;
            let status: String = row.get(2)?;
            let prompt: String = row.get(3)?;
            let acp_title: Option<String> = row.get(4)?;
            let note_title: Option<String> = row.get(5)?;
            let review_title: Option<String> = row.get(6)?;
            // The same rule per kind as the branch timeline's row for the
            // same session, so a badge and the branch card agree.
            let title = match session_type.as_str() {
                "commit" => Some(super::pending_commit_subject(
                    acp_title.as_deref(),
                    Some(prompt.as_str()),
                )),
                "note" => note_title,
                _ => super::review_title(review_title, Some(status.as_str()), acp_title.as_deref()),
            };
            let parent: String = row.get(8)?;
            Ok((
                parent,
                ChildSessionInfo {
                    session_id: row.get(0)?,
                    session_type,
                    status,
                    title,
                    branch_id: row.get(7)?,
                },
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(children)
}
