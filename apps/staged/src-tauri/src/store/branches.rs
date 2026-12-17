//! Branch CRUD operations.

use rusqlite::{params, Connection, OptionalExtension};

use super::models::{Branch, BranchType, DeferredPush, WorkspaceStatus};
use super::project_repos::remove_unused_repo_row;
use super::{now_timestamp, Store, StoreChange, StoreError};

/// The PR fields that carry domain state — everything
/// [`Store::update_branch_pr_status`] writes except the `pr_fetched_at` /
/// `updated_at` timestamps, which advance on every poll.
#[derive(PartialEq)]
struct PrStatusFields {
    state: Option<String>,
    checks_status: Option<String>,
    review_decision: Option<String>,
    mergeable: Option<bool>,
    draft: Option<bool>,
    url: Option<String>,
    updated_at: Option<i64>,
    head_sha: Option<String>,
    title: Option<String>,
}

/// The `branches` columns [`Store::row_to_branch`] reads, in its order.
const BRANCH_COLUMNS: &str = "id, project_id, project_repo_id, branch_name, base_branch, pr_number,
    branch_type, workspace_name, workspace_status,
    pr_state, pr_checks_status, pr_review_decision, pr_mergeable, pr_draft,
    pr_url, pr_updated_at, pr_fetched_at, pr_head_sha, setup_complete,
    created_at, updated_at, pr_title, deferred_push, deferred_push_requested_at, head_repo";

impl Store {
    pub fn create_branch(&self, branch: &Branch) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        if let Err(e) = conn.execute(
            "INSERT INTO branches (id, project_id, project_repo_id, branch_name, base_branch, pr_number,
                branch_type, workspace_name, workspace_status,
                pr_state, pr_checks_status, pr_review_decision, pr_mergeable, pr_draft,
                pr_url, pr_updated_at, pr_fetched_at, pr_head_sha, setup_complete, created_at, updated_at,
                pr_title, deferred_push, deferred_push_requested_at, head_repo)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
            params![
                branch.id,
                branch.project_id,
                branch.project_repo_id,
                branch.branch_name,
                branch.base_branch,
                branch.pr_number.map(|n| n as i64),
                branch.branch_type.as_str(),
                branch.workspace_name,
                branch.workspace_status.as_ref().map(|s| s.as_str()),
                branch.pr_state,
                branch.pr_checks_status,
                branch.pr_review_decision,
                branch.pr_mergeable.map(|b| if b { 1 } else { 0 }),
                branch.pr_draft.map(|b| if b { 1 } else { 0 }),
                branch.pr_url,
                branch.pr_updated_at,
                branch.pr_fetched_at,
                branch.pr_head_sha,
                if branch.setup_complete { 1 } else { 0 },
                branch.created_at,
                branch.updated_at,
                branch.pr_title,
                branch.deferred_push.map(|d| d.as_column_name()),
                branch.deferred_push.map(|d| d.requested_at),
                branch.head_repo,
            ],
        ) {
            if is_duplicate_branch_error(&e) {
                let scope = if branch.project_repo_id.is_some() {
                    "for this repository in the project"
                } else {
                    "for this project"
                };
                return Err(StoreError(format!(
                    "Branch '{}' is already tracked {}.",
                    branch.branch_name, scope
                )));
            }
            return Err(e.into());
        }
        self.publish(StoreChange::Branch {
            branch_id: branch.id.clone(),
            project_id: Some(branch.project_id.clone()),
        });
        Ok(())
    }

    pub fn get_branch(&self, id: &str) -> Result<Option<Branch>, StoreError> {
        let conn = self.read_conn();
        Self::row_to_branch_query(
            &conn,
            &format!("SELECT {BRANCH_COLUMNS} FROM branches WHERE id = ?1"),
            params![id],
        )
    }

    pub fn list_branches_for_project(&self, project_id: &str) -> Result<Vec<Branch>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {BRANCH_COLUMNS} FROM branches WHERE project_id = ?1 ORDER BY created_at ASC"
        ))?;
        let rows = stmt.query_map(params![project_id], Self::row_to_branch)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_branch_ids(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare("SELECT id FROM branches")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn update_branch_base(&self, id: &str, base_branch: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE branches SET base_branch = ?1, updated_at = ?2 WHERE id = ?3",
            params![base_branch, now_timestamp(), id],
        )?;
        self.publish_with(|| StoreChange::Branch {
            branch_id: id.to_string(),
            project_id: Self::branch_project_id(&conn, id),
        });
        Ok(())
    }

    /// Move a branch's base to the one its pull request has on GitHub, if
    /// the branch is still as the caller read it: it links `pr_number` and
    /// its base is `seen_base`, the stored value the caller compared against.
    /// Returns whether the base was written.
    ///
    /// The caller read the branch, then asked GitHub, and writes here. In
    /// between, the branch can have been linked to another pull request,
    /// whose base this is not, or had its base changed in Staged, which is
    /// newer than what GitHub answered. Either leaves the row alone: nothing
    /// is written and nothing is published, and the next poll reads the
    /// branch as it is now.
    pub fn update_branch_base_for_pr(
        &self,
        id: &str,
        pr_number: u64,
        seen_base: &str,
        base_branch: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE branches SET base_branch = ?1, updated_at = ?2
             WHERE id = ?3 AND pr_number = ?4 AND base_branch = ?5 AND base_branch <> ?1",
            params![
                base_branch,
                now_timestamp(),
                id,
                pr_number as i64,
                seen_base
            ],
        )?;
        if rows > 0 {
            self.publish_with(|| StoreChange::Branch {
                branch_id: id.to_string(),
                project_id: Self::branch_project_id(&conn, id),
            });
        }
        Ok(rows > 0)
    }

    /// Arm (`Some`) or clear (`None`) the branch's deferred push.
    ///
    /// Publishes `Branch`, like the other branch setters: clients refetch the
    /// branch list on it, which is what shows or hides the PR menu's Cancel
    /// row and the timeline's footer row. No dedicated event.
    pub fn set_branch_deferred_push(
        &self,
        id: &str,
        deferred: Option<DeferredPush>,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE branches SET deferred_push = ?1, deferred_push_requested_at = ?2, updated_at = ?3
             WHERE id = ?4",
            params![
                deferred.map(|d| d.as_column_name()),
                deferred.map(|d| d.requested_at),
                now_timestamp(),
                id
            ],
        )?;
        self.publish_with(|| StoreChange::Branch {
            branch_id: id.to_string(),
            project_id: Self::branch_project_id(&conn, id),
        });
        Ok(())
    }

    /// Every branch with a deferred push armed, within `project_id` when
    /// given. The startup pass and the project-session-ended kick read this.
    pub fn branch_ids_with_deferred_push(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id FROM branches
             WHERE deferred_push IS NOT NULL AND (?1 IS NULL OR project_id = ?1)
             ORDER BY id",
        )?;
        let branch_ids = stmt
            .query_map(params![project_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(branch_ids)
    }

    pub fn update_branch_name(&self, id: &str, branch_name: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE branches SET branch_name = ?1, updated_at = ?2 WHERE id = ?3",
            params![branch_name, now_timestamp(), id],
        )?;
        self.publish_with(|| StoreChange::Branch {
            branch_id: id.to_string(),
            project_id: Self::branch_project_id(&conn, id),
        });
        Ok(())
    }

    /// Update the workspace status for a remote branch.
    ///
    /// The Blox poller calls this for every active workspace on every cycle, so
    /// the common case is rewriting the value already stored. The `IS NOT` guard
    /// makes the statement its own change detector: an unchanged status matches
    /// no row, so nothing is written and nothing is published. `rows > 0`
    /// therefore means "the status actually moved" — the same shape as
    /// [`Store::mark_branch_setup_complete`], and the same contract as the
    /// compare-before-publish in [`Store::update_branch_pr_status`]. (Unlike
    /// that method the write itself is skippable: the only column a no-op would
    /// touch is `updated_at`, which nothing reads.)
    ///
    /// Returns whether the status moved, so a caller that must act on the
    /// transition itself — a workspace reaching `Running` kicks the branch's
    /// session queue — keys off the same detector the publish does.
    pub fn update_branch_workspace_status(
        &self,
        id: &str,
        status: &WorkspaceStatus,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE branches SET workspace_status = ?1, updated_at = ?2
             WHERE id = ?3 AND workspace_status IS NOT ?1",
            params![status.as_str(), now_timestamp(), id],
        )?;
        let changed = rows > 0;
        if changed {
            self.publish_with(|| StoreChange::Branch {
                branch_id: id.to_string(),
                project_id: Self::branch_project_id(&conn, id),
            });
        }
        Ok(changed)
    }

    /// Update workspace status for all branches sharing a given workspace name.
    /// Returns the IDs of all branches on the workspace, moved or not — both
    /// callers read an empty vec as "no such workspace" and surface an error, so
    /// resuming a workspace whose branches already hold `status` must not come
    /// back empty. Only the branches whose status actually moved publish, for
    /// the reason spelled out on [`Store::update_branch_workspace_status`].
    pub fn update_workspace_status_by_workspace_name(
        &self,
        workspace_name: &str,
        status: &WorkspaceStatus,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let now = now_timestamp();
        // Snapshotted before the write; the set is identical either side of it
        // (the connection lock is held throughout and the UPDATE touches
        // neither `workspace_name` nor row existence).
        let mut stmt =
            conn.prepare("SELECT id, workspace_status FROM branches WHERE workspace_name = ?1")?;
        let previous: Vec<(String, Option<String>)> = stmt
            .query_map(params![workspace_name], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        conn.execute(
            "UPDATE branches SET workspace_status = ?1, updated_at = ?2
             WHERE workspace_name = ?3 AND workspace_status IS NOT ?1",
            params![status.as_str(), now, workspace_name],
        )?;
        for (id, prev) in &previous {
            if prev.as_deref() != Some(status.as_str()) {
                self.publish_with(|| StoreChange::Branch {
                    branch_id: id.clone(),
                    project_id: Self::branch_project_id(&conn, id),
                });
            }
        }
        Ok(previous.into_iter().map(|(id, _)| id).collect())
    }

    /// Update the PR number for a branch.
    ///
    /// `pr_title` is the PR's title when the caller already has it in hand —
    /// detection and linking read it from the PR list they fetch — so the
    /// title is searchable before the next status poll. `None` keeps the
    /// stored title if the branch keeps its PR and drops it otherwise, so a
    /// branch relinked (or unlinked) never shows another PR's title.
    pub fn update_branch_pr_number(
        &self,
        id: &str,
        pr_number: Option<u64>,
        pr_title: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        // SET expressions read the row as it was, so `pr_number IS ?1` asks
        // whether the PR is unchanged.
        conn.execute(
            "UPDATE branches SET
                pr_number = ?1,
                pr_title = CASE
                    WHEN ?2 IS NOT NULL THEN ?2
                    WHEN pr_number IS ?1 THEN pr_title
                    ELSE NULL
                END,
                updated_at = ?3
             WHERE id = ?4",
            params![pr_number.map(|n| n as i64), pr_title, now_timestamp(), id],
        )?;
        self.publish_with(|| StoreChange::Branch {
            branch_id: id.to_string(),
            project_id: Self::branch_project_id(&conn, id),
        });
        Ok(())
    }

    /// Update PR status fields for a branch.
    ///
    /// The PR poll scheduler calls this after *every* `gh` fetch, so the write
    /// itself is unconditional — `pr_fetched_at` and `updated_at` always
    /// advance — but the change feed only speaks up when the nine domain
    /// fields actually move. A timestamp-only refresh is deliberately silent:
    /// publishing it would drop every window's timeline and diff caches for
    /// every branch with a PR, once per poll cycle. Freshness reaches the UI
    /// through the cheap in-place `pr-status-changed` event instead. A title
    /// edit does publish, since the event doesn't carry the title.
    ///
    /// Unlike the other fields, a `None` `pr_title` keeps the stored title: a
    /// fetch always carries one, so `None` only comes from the clear after a
    /// push, which leaves the PR's title as it was.
    ///
    /// `polled_pr_number` is the PR a fetch asked `gh` about. With `Some`, the
    /// write only lands while the branch still links that PR: a poll reads
    /// the number, then waits seconds on `gh`, and a relink or unlink in that
    /// window must not get the old PR's status and title written over it.
    /// `None` (the clear after a push) writes regardless. Returns whether the
    /// row was written, so a caller can skip emitting a status it dropped.
    #[allow(clippy::too_many_arguments)]
    pub fn update_branch_pr_status(
        &self,
        id: &str,
        polled_pr_number: Option<u64>,
        pr_state: Option<String>,
        pr_checks_status: Option<String>,
        pr_review_decision: Option<String>,
        pr_mergeable: Option<bool>,
        pr_draft: Option<bool>,
        pr_url: Option<String>,
        pr_updated_at: Option<i64>,
        pr_head_sha: Option<String>,
        pr_title: Option<String>,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let now = now_timestamp();
        // Snapshot the domain fields before the write. `None` means the row is
        // gone or unreadable, which compares as "changed" — the `rows > 0`
        // guard below is what suppresses the publish for a missing branch, so
        // a failed read never swallows a real change.
        let previous = Self::read_pr_status_fields(&conn, id);
        let incoming = PrStatusFields {
            state: pr_state,
            checks_status: pr_checks_status,
            review_decision: pr_review_decision,
            mergeable: pr_mergeable,
            draft: pr_draft,
            url: pr_url,
            updated_at: pr_updated_at,
            head_sha: pr_head_sha,
            title: pr_title.or_else(|| previous.as_ref().and_then(|p| p.title.clone())),
        };
        let rows = conn.execute(
            "UPDATE branches SET
                pr_state = ?1,
                pr_checks_status = ?2,
                pr_review_decision = ?3,
                pr_mergeable = ?4,
                pr_draft = ?5,
                pr_url = ?6,
                pr_updated_at = ?7,
                pr_fetched_at = ?8,
                pr_head_sha = ?9,
                updated_at = ?10,
                pr_title = COALESCE(?12, pr_title)
             WHERE id = ?11 AND (?13 IS NULL OR pr_number = ?13)",
            params![
                incoming.state,
                incoming.checks_status,
                incoming.review_decision,
                incoming.mergeable.map(|b| if b { 1 } else { 0 }),
                incoming.draft.map(|b| if b { 1 } else { 0 }),
                incoming.url,
                incoming.updated_at,
                now,
                incoming.head_sha,
                now,
                id,
                incoming.title,
                polled_pr_number.map(|n| n as i64),
            ],
        )?;
        if rows > 0 && previous.as_ref() != Some(&incoming) {
            self.publish_with(|| StoreChange::Branch {
                branch_id: id.to_string(),
                project_id: Self::branch_project_id(&conn, id),
            });
        }
        Ok(rows > 0)
    }

    /// Read the PR fields that carry domain state, for the
    /// compare-before-publish in [`Store::update_branch_pr_status`].
    /// `None` on a missing row or a read error.
    fn read_pr_status_fields(conn: &Connection, id: &str) -> Option<PrStatusFields> {
        conn.query_row(
            "SELECT pr_state, pr_checks_status, pr_review_decision, pr_mergeable,
                    pr_draft, pr_url, pr_updated_at, pr_head_sha, pr_title
             FROM branches WHERE id = ?1",
            params![id],
            |row| {
                Ok(PrStatusFields {
                    state: row.get(0)?,
                    checks_status: row.get(1)?,
                    review_decision: row.get(2)?,
                    mergeable: row.get::<_, Option<i64>>(3)?.map(|b| b != 0),
                    draft: row.get::<_, Option<i64>>(4)?.map(|b| b != 0),
                    url: row.get(5)?,
                    updated_at: row.get(6)?,
                    head_sha: row.get(7)?,
                    title: row.get(8)?,
                })
            },
        )
        .ok()
    }

    /// Atomically mark a branch as having completed its initial setup (worktree
    /// created and prerun actions have had the opportunity to run).
    ///
    /// Returns `true` if the flag was actually flipped (i.e. this caller
    /// "won" the race), `false` if the branch was already marked complete.
    /// Callers should only run prerun actions when this returns `true`.
    pub fn mark_branch_setup_complete(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE branches SET setup_complete = 1, updated_at = ?1 WHERE id = ?2 AND setup_complete = 0",
            params![now_timestamp(), id],
        )?;
        if rows > 0 {
            self.publish_with(|| StoreChange::Branch {
                branch_id: id.to_string(),
                project_id: Self::branch_project_id(&conn, id),
            });
        }
        Ok(rows > 0)
    }

    pub fn delete_branch(&self, id: &str) -> Result<(), StoreError> {
        self.delete_branch_row(id, false).map(|_| ())
    }

    /// Delete a branch, and the repo row it was on when no other branch is
    /// left on that row. Returns whether the repo row went.
    ///
    /// A repo row with no branch would still count as attached, and refuse
    /// the repository being added again. The branch and the row go in one
    /// transaction, and the row goes only if no branch points at it then, so
    /// a branch added to the row meanwhile keeps it. See
    /// [`Store::remove_unused_project_repo`] for what removing the row does
    /// to the project's primary repo.
    pub fn delete_branch_and_unused_repo(&self, id: &str) -> Result<bool, StoreError> {
        self.delete_branch_row(id, true)
    }

    fn delete_branch_row(&self, id: &str, drop_unused_repo: bool) -> Result<bool, StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tool_images = Self::tool_image_rows(&conn);
        let tx = conn.transaction()?;
        // Resolved before the row disappears, published only if the delete lands.
        // A no-op delete (two windows racing to remove the same branch) would
        // otherwise publish `project_id: None`, which the frontend reads as its
        // widest tier: drop every cached branch list and refetch in every window.
        let found: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT project_id, project_repo_id FROM branches WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((project_id, repo_id)) = found else {
            return Ok(false);
        };
        tx.execute("DELETE FROM branches WHERE id = ?1", params![id])?;
        let repo_removed = match repo_id.filter(|_| drop_unused_repo) {
            Some(repo_id) => remove_unused_repo_row(&tx, &repo_id, now_timestamp())?.is_some(),
            None => false,
        };
        tx.commit()?;
        self.publish(StoreChange::Branch {
            branch_id: id.to_string(),
            project_id: Some(project_id.clone()),
        });
        if repo_removed {
            self.publish(StoreChange::Project {
                project_id: Some(project_id),
            });
        }
        // Whatever messages the cascade took, the image files only their
        // tool rows used go too.
        let dropped_tool_images = Self::tool_image_rows(&conn) != tool_images;
        drop(conn);
        if dropped_tool_images {
            self.remove_tool_images_after_delete();
        }
        Ok(repo_removed)
    }

    fn row_to_branch(row: &rusqlite::Row) -> rusqlite::Result<Branch> {
        let pr_number: Option<i64> = row.get(5)?;
        let branch_type_str: String = row.get(6)?;
        let workspace_status_str: Option<String> = row.get(8)?;
        let pr_mergeable: Option<i64> = row.get(12)?;
        let pr_draft: Option<i64> = row.get(13)?;
        let setup_complete: i64 = row.get(18)?;
        let deferred_push_name: Option<String> = row.get(22)?;
        let deferred_push_requested_at: Option<i64> = row.get(23)?;
        Ok(Branch {
            id: row.get(0)?,
            project_id: row.get(1)?,
            project_repo_id: row.get(2)?,
            branch_name: row.get(3)?,
            base_branch: row.get(4)?,
            pr_number: pr_number.map(|n| n as u64),
            head_repo: row.get(24)?,
            branch_type: branch_type_str.parse().unwrap_or(BranchType::Local),
            workspace_name: row.get(7)?,
            workspace_status: workspace_status_str.and_then(|s| s.parse().ok()),
            pr_state: row.get(9)?,
            pr_checks_status: row.get(10)?,
            pr_review_decision: row.get(11)?,
            pr_mergeable: pr_mergeable.map(|b| b != 0),
            pr_draft: pr_draft.map(|b| b != 0),
            pr_url: row.get(14)?,
            pr_updated_at: row.get(15)?,
            pr_fetched_at: row.get(16)?,
            pr_head_sha: row.get(17)?,
            setup_complete: setup_complete != 0,
            deferred_push: deferred_push_name.and_then(|name| {
                DeferredPush::parse(&name, deferred_push_requested_at.unwrap_or_default())
            }),
            created_at: row.get(19)?,
            updated_at: row.get(20)?,
            pr_title: row.get(21)?,
        })
    }

    fn row_to_branch_query(
        conn: &Connection,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<Option<Branch>, StoreError> {
        conn.query_row(sql, params, Self::row_to_branch)
            .optional()
            .map_err(Into::into)
    }
}

fn is_duplicate_branch_error(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(_, Some(msg)) => {
            msg.contains("UNIQUE constraint failed")
                && msg.contains("branches.project_id")
                && msg.contains("branches.project_repo_id")
                && msg.contains("branches.branch_name")
        }
        _ => false,
    }
}
