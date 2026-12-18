//! Project repository CRUD operations.

use rusqlite::{params, OptionalExtension};

use super::branch_move::elect_primary_repo;
use super::models::ProjectRepo;
use super::{now_timestamp, Store, StoreChange, StoreError};

impl Store {
    /// Attach a repository to a project.
    ///
    /// `first_branch_name` is the name of the branch the repo is attached
    /// with. It fills `project_repos.branch_name`, which is `NOT NULL`, and
    /// is written this once: a row can hold several branches, so the column
    /// is not kept in step with any of them and nothing reads it. A repo's
    /// branches are the `branches` rows that point at it.
    pub fn create_project_repo(
        &self,
        repo: &ProjectRepo,
        first_branch_name: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        if let Err(e) = conn.execute(
            "INSERT INTO project_repos (id, project_id, github_repo, branch_name, subpath, is_primary, reason, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                repo.id,
                repo.project_id,
                repo.github_repo,
                first_branch_name,
                repo.subpath,
                if repo.is_primary { 1 } else { 0 },
                repo.reason,
                repo.created_at,
                repo.updated_at,
            ],
        ) {
            if is_duplicate_project_repo_error(&e) {
                let subpath_hint = repo
                    .subpath
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" at subpath '{s}'"))
                    .unwrap_or_default();
                return Err(StoreError(format!(
                    "Repository '{}'{} {ALREADY_ATTACHED}",
                    repo.github_repo, subpath_hint
                )));
            }
            return Err(e.into());
        }
        self.publish(StoreChange::Project {
            project_id: Some(repo.project_id.clone()),
        });
        Ok(())
    }

    pub fn get_project_repo(&self, id: &str) -> Result<Option<ProjectRepo>, StoreError> {
        let conn = self.read_conn();
        conn.query_row(
            "SELECT id, project_id, github_repo, subpath, is_primary, reason, created_at, updated_at
             FROM project_repos WHERE id = ?1",
            params![id],
            Self::row_to_project_repo,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_project_repos(&self, project_id: &str) -> Result<Vec<ProjectRepo>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, project_id, github_repo, subpath, is_primary, reason, created_at, updated_at
             FROM project_repos WHERE project_id = ?1
             ORDER BY is_primary DESC, created_at ASC",
        )?;
        let rows = stmt.query_map(params![project_id], Self::row_to_project_repo)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn get_primary_project_repo(
        &self,
        project_id: &str,
    ) -> Result<Option<ProjectRepo>, StoreError> {
        let conn = self.read_conn();
        conn.query_row(
            "SELECT id, project_id, github_repo, subpath, is_primary, reason, created_at, updated_at
             FROM project_repos WHERE project_id = ?1 AND is_primary = 1
             ORDER BY created_at ASC LIMIT 1",
            params![project_id],
            Self::row_to_project_repo,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn set_primary_project_repo(
        &self,
        project_id: &str,
        repo_id: &str,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let now = now_timestamp();
        conn.execute(
            "UPDATE project_repos SET is_primary = 0, updated_at = ?1 WHERE project_id = ?2",
            params![now, project_id],
        )?;
        conn.execute(
            "UPDATE project_repos SET is_primary = 1, updated_at = ?1 WHERE id = ?2 AND project_id = ?3",
            params![now, repo_id, project_id],
        )?;
        self.publish(StoreChange::Project {
            project_id: Some(project_id.to_string()),
        });
        Ok(())
    }

    pub fn clear_project_repo_reason(&self, repo_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE project_repos SET reason = NULL, updated_at = ?1 WHERE id = ?2",
            params![now_timestamp(), repo_id],
        )?;
        self.publish_with(|| StoreChange::Project {
            project_id: Self::lookup_id(
                &conn,
                "SELECT project_id FROM project_repos WHERE id = ?1",
                repo_id,
            ),
        });
        Ok(())
    }

    /// Take a repository out of a project: delete its row, and when it was
    /// the primary repo, promote the oldest repo left and denormalize it
    /// onto the project (or clear that when none is left).
    ///
    /// Only a row no branch points at is removed, so its branches are
    /// deleted first. `branches.project_repo_id` is `ON DELETE SET NULL`:
    /// removing a row from under a branch would leave that branch resolving
    /// to the project's primary repo instead. Returns whether the row went;
    /// `false` is a row that still has a branch, or no such row.
    pub fn remove_unused_project_repo(&self, repo_id: &str) -> Result<bool, StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let removed_from = remove_unused_repo_row(&tx, repo_id, now_timestamp())?;
        tx.commit()?;
        // Published only if the delete lands. A no-op would otherwise publish
        // `project_id: None`, which the frontend reads as its widest tier:
        // drop every cached project-repo list and refetch in every window.
        match removed_from {
            Some(project_id) => {
                self.publish(StoreChange::Project {
                    project_id: Some(project_id),
                });
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// What `project_repos.branch_name` holds for a row, for tests of what
    /// writes it. The column is not on [`ProjectRepo`], and nothing outside
    /// tests reads it.
    #[cfg(test)]
    pub(crate) fn project_repo_first_branch_name(&self, repo_id: &str) -> Option<String> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT branch_name FROM project_repos WHERE id = ?1",
                params![repo_id],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
    }

    fn row_to_project_repo(row: &rusqlite::Row) -> rusqlite::Result<ProjectRepo> {
        let is_primary_i64: i64 = row.get(4)?;
        Ok(ProjectRepo {
            id: row.get(0)?,
            project_id: row.get(1)?,
            github_repo: row.get(2)?,
            subpath: row.get(3)?,
            is_primary: is_primary_i64 == 1,
            reason: row.get(5)?,
            created_at: row.get(6)?,
            updated_at: row.get(7)?,
        })
    }
}

/// Delete the repo row `repo_id` if no branch points at it, and return the
/// project it was in. A row that was the project's primary has the next
/// one elected in its place. `None` when the row stays or is not there.
pub(super) fn remove_unused_repo_row(
    tx: &rusqlite::Transaction<'_>,
    repo_id: &str,
    now: i64,
) -> Result<Option<String>, StoreError> {
    let removed: Option<(String, bool)> = tx
        .query_row(
            "DELETE FROM project_repos
              WHERE id = ?1
                AND NOT EXISTS (SELECT 1 FROM branches WHERE project_repo_id = ?1)
              RETURNING project_id, is_primary",
            params![repo_id],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
        )
        .optional()?;
    let Some((project_id, was_primary)) = removed else {
        return Ok(None);
    };
    // A repo that was not the primary leaves the project row as it is.
    if was_primary {
        elect_primary_repo(tx, &project_id, now)?;
    }
    Ok(Some(project_id))
}

/// How [`Store::create_project_repo`]'s refusal of a repo + subpath the
/// project already has ends.
const ALREADY_ATTACHED: &str = "is already attached to this project.";

/// Whether `error` is [`Store::create_project_repo`]'s refusal of a repo +
/// subpath the project already has, as opposed to any other reason an add
/// can fail for. The refusal travels as text, so it is told by its wording,
/// which is written here and nowhere else.
pub(crate) fn is_already_attached_refusal(error: &str) -> bool {
    error.starts_with("Repository '") && error.ends_with(ALREADY_ATTACHED)
}

fn is_duplicate_project_repo_error(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(_, Some(msg)) => {
            msg.contains("idx_project_repos_unique")
                || (msg.contains("UNIQUE constraint failed")
                    && msg.contains("project_repos.project_id")
                    && msg.contains("project_repos.github_repo"))
        }
        _ => false,
    }
}
