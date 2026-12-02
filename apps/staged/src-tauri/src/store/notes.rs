//! Note CRUD operations.

use rusqlite::{params, OptionalExtension};

use super::models::Note;
use super::note_versions::is_revision;
use super::{now_timestamp, Store, StoreChange, StoreError};

/// [`Store::get_note_by_session`]. `?1` is the session id. Answered from
/// `idx_notes_session` (migration 0055); the text is here so
/// `note_session_index_tests.rs` can ask SQLite for the plan of what the store
/// runs.
pub(super) const NOTE_BY_SESSION_SQL: &str =
    "SELECT id, branch_id, session_id, title, content, created_at, updated_at, completed_at, suggested_next_commit_step, suggested_next_note_step, parent_project_note_id, subtype, read_at
     FROM notes WHERE session_id = ?1";

/// What the session runner's write reads of the row it is about to replace,
/// in `notes` or `project_notes`: enough to tell a republish from a change,
/// and to keep the outgoing text as a version.
pub(super) struct StoredNoteText {
    pub title: String,
    pub content: String,
    pub suggested_next_commit_step: Option<String>,
    pub suggested_next_note_step: Option<String>,
    pub updated_at: i64,
}

impl Store {
    pub fn create_note(&self, note: &Note) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        Self::insert_note(&conn, note)?;
        self.publish(StoreChange::Notes {
            branch_id: Some(note.branch_id.clone()),
            project_id: None,
        });
        Ok(())
    }

    /// Like [`Store::create_note`], but if the requested title collides with
    /// an existing note on the same branch, append ` (2)`, ` (3)`, … to make
    /// it unique (filesystem "Untitled (2).txt" convention). Lookup and
    /// insert run under one connection lock so concurrent saves can't pick
    /// the same suffix.
    ///
    /// Empty titles are left untouched — those are session stubs that get
    /// their title filled in later by the runner.
    pub fn create_note_with_unique_title(&self, note: &mut Note) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        if !note.title.is_empty() {
            note.title =
                Self::resolve_unique_note_title(&conn, &note.branch_id, &note.title, None)?;
        }
        Self::insert_note(&conn, note)?;
        self.publish(StoreChange::Notes {
            branch_id: Some(note.branch_id.clone()),
            project_id: None,
        });
        Ok(())
    }

    pub(super) fn insert_note(conn: &rusqlite::Connection, note: &Note) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO notes (id, branch_id, session_id, title, content, created_at, updated_at, completed_at, suggested_next_commit_step, suggested_next_note_step, parent_project_note_id, subtype, read_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                note.id,
                note.branch_id,
                note.session_id,
                note.title,
                note.content,
                note.created_at,
                note.updated_at,
                note.completed_at,
                note.suggested_next_commit_step,
                note.suggested_next_note_step,
                note.parent_project_note_id,
                note.subtype,
                note.read_at,
            ],
        )?;
        Ok(())
    }

    /// Pick a title that is unique among the branch's notes. `exclude_id` is the
    /// note being renamed, so re-saving a written note under its own title keeps
    /// that title instead of collecting a ` (2)` suffix on every save.
    pub(super) fn resolve_unique_note_title(
        conn: &rusqlite::Connection,
        branch_id: &str,
        base: &str,
        exclude_id: Option<&str>,
    ) -> Result<String, StoreError> {
        let mut stmt =
            conn.prepare("SELECT title FROM notes WHERE branch_id = ?1 AND id IS NOT ?2")?;
        let titles: Vec<String> = stmt
            .query_map(params![branch_id, exclude_id], |row| row.get(0))?
            .collect::<Result<_, _>>()?;

        if !titles.iter().any(|t| t == base) {
            return Ok(base.to_string());
        }

        let prefix = format!("{base} (");
        let max_n = titles
            .iter()
            .filter_map(|t| {
                let rest = t.strip_prefix(&prefix)?;
                let num = rest.strip_suffix(')')?;
                let n = num.parse::<u32>().ok()?;
                (n >= 2).then_some(n)
            })
            .max()
            .unwrap_or(1);

        Ok(format!("{base} ({})", max_n + 1))
    }

    pub fn get_note(&self, id: &str) -> Result<Option<Note>, StoreError> {
        let conn = self.read_conn();
        conn.query_row(
            "SELECT id, branch_id, session_id, title, content, created_at, updated_at, completed_at, suggested_next_commit_step, suggested_next_note_step, parent_project_note_id, subtype, read_at
             FROM notes WHERE id = ?1",
            params![id],
            Self::row_to_note,
        )
        .optional()
        .map_err(Into::into)
    }

    /// List the notes visible in a branch's UI timeline (and the `#`-autocomplete
    /// items derived from it). Child notes are excluded: that is a *UI-visibility*
    /// rule — they are shown under their parent project note instead. Agent branch
    /// history wants every note, so it uses [`Store::list_all_notes_for_branch`].
    pub fn list_notes_for_branch(&self, branch_id: &str) -> Result<Vec<Note>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, branch_id, session_id, title, content, created_at, updated_at, completed_at, suggested_next_commit_step, suggested_next_note_step, parent_project_note_id, subtype, read_at
             FROM notes WHERE branch_id = ?1 AND parent_project_note_id IS NULL
             ORDER BY COALESCE(completed_at, created_at) DESC, created_at DESC",
        )?;
        let rows = stmt.query_map(params![branch_id], Self::row_to_note)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// List every note on a branch, including child notes. This is the branch-history
    /// path: agents need to read the child notes their parent project note references,
    /// even though the UI timeline hides them (see [`Store::list_notes_for_branch`]).
    pub fn list_all_notes_for_branch(&self, branch_id: &str) -> Result<Vec<Note>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, branch_id, session_id, title, content, created_at, updated_at, completed_at, suggested_next_commit_step, suggested_next_note_step, parent_project_note_id, subtype, read_at
             FROM notes WHERE branch_id = ?1
             ORDER BY COALESCE(completed_at, created_at) DESC, created_at DESC",
        )?;
        let rows = stmt.query_map(params![branch_id], Self::row_to_note)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// List the child notes aggregated under a given project note. This is the
    /// dedicated path the parent project-note view uses to fetch its children;
    /// they are excluded from `list_notes_for_branch` for UI visibility, but still
    /// appear in agent branch history via `list_all_notes_for_branch`.
    pub fn list_child_notes(&self, parent_project_note_id: &str) -> Result<Vec<Note>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT id, branch_id, session_id, title, content, created_at, updated_at, completed_at, suggested_next_commit_step, suggested_next_note_step, parent_project_note_id, subtype, read_at
             FROM notes WHERE parent_project_note_id = ?1
             ORDER BY COALESCE(completed_at, created_at) DESC, created_at DESC",
        )?;
        let rows = stmt.query_map(params![parent_project_note_id], Self::row_to_note)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Find a note linked to a given session (regardless of content).
    pub fn get_note_by_session(&self, session_id: &str) -> Result<Option<Note>, StoreError> {
        let conn = self.read_conn();
        conn.query_row(NOTE_BY_SESSION_SQL, params![session_id], Self::row_to_note)
            .optional()
            .map_err(Into::into)
    }

    /// Find an empty note (content = '') linked to a given session.
    pub fn get_empty_note_by_session(&self, session_id: &str) -> Result<Option<Note>, StoreError> {
        let conn = self.read_conn();
        conn.query_row(
            "SELECT id, branch_id, session_id, title, content, created_at, updated_at, completed_at, suggested_next_commit_step, suggested_next_note_step, parent_project_note_id, subtype, read_at
             FROM notes WHERE session_id = ?1 AND content = ''",
            params![session_id],
            Self::row_to_note,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Update a note's title, content, and optional suggested next steps.
    ///
    /// This is the session runner's write, so a new title or body is the agent
    /// revising the note: it clears `read_at`, and the note reads as unread
    /// until the user sees the new content. A change to the suggested next
    /// steps alone leaves it read. User edits go through
    /// [`Store::update_written_note`], which leaves it alone.
    ///
    /// The text a revision replaces is kept as a version in the same
    /// transaction (see `note_versions`), unless it was the empty body of a
    /// stub this write is filling for the first time.
    pub fn update_note_title_and_content(
        &self,
        id: &str,
        title: &str,
        content: &str,
        suggested_next_commit_step: Option<&str>,
        suggested_next_note_step: Option<&str>,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        // The session runner extracts the note from each completed turn's output, and a
        // turn can legitimately re-emit an identical note. Without this short-circuit,
        // `updated_at` would advance on such turns, defeating any freshness comparison
        // that relies on it.
        if let Some(current) = Self::stored_note_text(&tx, "notes", id)? {
            if current.title == title
                && current.content == content
                && current.suggested_next_commit_step.as_deref() == suggested_next_commit_step
                && current.suggested_next_note_step.as_deref() == suggested_next_note_step
            {
                return Ok(());
            }
            if is_revision(&current.title, &current.content, title, content) {
                Self::snapshot_note_version(
                    &tx,
                    id,
                    &current.title,
                    &current.content,
                    current.updated_at,
                )?;
            }
        }
        let now = now_timestamp();
        tx.execute(
            "UPDATE notes SET title = ?1, content = ?2, updated_at = ?3, completed_at = COALESCE(completed_at, ?4), suggested_next_commit_step = ?5, suggested_next_note_step = ?6, read_at = CASE WHEN title = ?1 AND content = ?2 THEN read_at ELSE NULL END WHERE id = ?7",
            params![title, content, now, now, suggested_next_commit_step, suggested_next_note_step, id],
        )?;
        tx.commit()?;
        self.publish_with(|| StoreChange::Notes {
            branch_id: Self::lookup_id(&conn, "SELECT branch_id FROM notes WHERE id = ?1", id),
            project_id: None,
        });
        Ok(())
    }

    /// Replace a note's body alone. Only tests call this; unlike the two
    /// writes the app uses it keeps no version of the body it replaces.
    pub fn update_note_content(&self, id: &str, content: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let now = now_timestamp();
        conn.execute(
            "UPDATE notes SET content = ?1, updated_at = ?2, completed_at = COALESCE(completed_at, ?3) WHERE id = ?4",
            params![content, now, now, id],
        )?;
        self.publish_with(|| StoreChange::Notes {
            branch_id: Self::lookup_id(&conn, "SELECT branch_id FROM notes WHERE id = ?1", id),
            project_id: None,
        });
        Ok(())
    }

    /// Rewrite a user-authored note's title and content, returning the saved row.
    ///
    /// Unlike [`Store::update_note_title_and_content`] (the session runner's path)
    /// this always advances `updated_at` — a user save is an explicit edit, not a
    /// re-extraction — and leaves the suggested next steps alone, since nothing
    /// regenerates them for a written note. Notes an agent produced are rejected:
    /// their content belongs to the session that wrote it.
    ///
    /// A save that changes the title or body keeps the text it replaces as a
    /// version, as the session runner's write does. A save that changes
    /// neither still advances `updated_at` but keeps nothing.
    pub fn update_written_note(
        &self,
        id: &str,
        title: &str,
        content: &str,
    ) -> Result<Note, StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let existing = tx
            .query_row(
                "SELECT id, branch_id, session_id, title, content, created_at, updated_at, completed_at, suggested_next_commit_step, suggested_next_note_step, parent_project_note_id, subtype, read_at
                 FROM notes WHERE id = ?1",
                params![id],
                Self::row_to_note,
            )
            .optional()?
            .ok_or_else(|| StoreError(format!("Note not found: {id}")))?;

        if !existing.is_written() {
            return Err(StoreError(format!(
                "Note {id} was produced by a session and cannot be edited"
            )));
        }

        let title = if title.is_empty() {
            title.to_string()
        } else {
            Self::resolve_unique_note_title(&tx, &existing.branch_id, title, Some(id))?
        };
        // Compared against the title as it will be stored, so a save under a
        // name another note holds is judged by the suffixed title it gets.
        if is_revision(&existing.title, &existing.content, &title, content) {
            Self::snapshot_note_version(
                &tx,
                id,
                &existing.title,
                &existing.content,
                existing.updated_at,
            )?;
        }
        let now = now_timestamp();
        // A written note is complete as soon as it is saved: no session will
        // fill it in later, and editing one down to a bare title (the whole
        // text in the title column, an empty body) must not make it look
        // pending to the consumers that skip generating notes.
        let completed_at = existing.completed_at.or(Some(now));
        tx.execute(
            "UPDATE notes SET title = ?1, content = ?2, updated_at = ?3, completed_at = ?4 WHERE id = ?5",
            params![title, content, now, completed_at, id],
        )?;
        tx.commit()?;
        self.publish(StoreChange::Notes {
            branch_id: Some(existing.branch_id.clone()),
            project_id: None,
        });

        Ok(Note {
            title,
            content: content.to_string(),
            updated_at: now,
            completed_at,
            ..existing
        })
    }

    pub fn mark_note_completed(&self, id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let now = now_timestamp();
        conn.execute(
            "UPDATE notes SET completed_at = COALESCE(completed_at, ?1) WHERE id = ?2",
            params![now, id],
        )?;
        self.publish_with(|| StoreChange::Notes {
            branch_id: Self::lookup_id(&conn, "SELECT branch_id FROM notes WHERE id = ?1", id),
            project_id: None,
        });
        Ok(())
    }

    /// Mark a note read or unread, returning the row as it now reads.
    ///
    /// A note is unread from the moment its content lands (`completed_at`),
    /// or an agent revises it, until the user opens it after that. Each write is skipped when it would
    /// change nothing — reopening a read note, or opening one whose session is
    /// still writing it, which reads as unread when it lands — so neither
    /// reloads the note lists.
    pub fn set_note_read(&self, id: &str, read: bool) -> Result<Note, StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = Self::write_read_at(&conn, "notes", id, read)?;
        let note = conn
            .query_row(
                "SELECT id, branch_id, session_id, title, content, created_at, updated_at, completed_at, suggested_next_commit_step, suggested_next_note_step, parent_project_note_id, subtype, read_at
                 FROM notes WHERE id = ?1",
                params![id],
                Self::row_to_note,
            )
            .optional()?
            .ok_or_else(|| StoreError(format!("Note not found: {id}")))?;
        if changed {
            self.publish(StoreChange::Notes {
                branch_id: Some(note.branch_id.clone()),
                project_id: None,
            });
        }
        Ok(note)
    }

    /// The text, suggested steps and `updated_at` a note holds now, from
    /// `table` (`notes` or `project_notes`). `None` when no row has the id.
    pub(super) fn stored_note_text(
        conn: &rusqlite::Connection,
        table: &'static str,
        id: &str,
    ) -> Result<Option<StoredNoteText>, StoreError> {
        conn.query_row(
            &format!(
                "SELECT title, content, suggested_next_commit_step, suggested_next_note_step, updated_at
                 FROM {table} WHERE id = ?1"
            ),
            params![id],
            |row| {
                Ok(StoredNoteText {
                    title: row.get(0)?,
                    content: row.get(1)?,
                    suggested_next_commit_step: row.get(2)?,
                    suggested_next_note_step: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// The `read_at` write behind [`Store::set_note_read`] and its project-note
    /// twin, on `table`. Returns whether the read state changed.
    ///
    /// Marking read stamps a time no earlier than `completed_at`, so a clock
    /// that stepped back since the note landed can't leave it unread.
    pub(super) fn write_read_at(
        conn: &rusqlite::Connection,
        table: &'static str,
        id: &str,
        read: bool,
    ) -> Result<bool, StoreError> {
        let changed = if read {
            conn.execute(
                &format!(
                    "UPDATE {table} SET read_at = MAX(?2, completed_at)
                     WHERE id = ?1 AND completed_at IS NOT NULL
                       AND (read_at IS NULL OR read_at < completed_at)"
                ),
                params![id, now_timestamp()],
            )?
        } else {
            conn.execute(
                &format!("UPDATE {table} SET read_at = NULL WHERE id = ?1 AND read_at IS NOT NULL"),
                params![id],
            )?
        };
        Ok(changed > 0)
    }

    pub fn delete_note(&self, id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        // Resolved before the row disappears, published only if the delete lands.
        let branch_id = Self::lookup_id(&conn, "SELECT branch_id FROM notes WHERE id = ?1", id);
        conn.execute("DELETE FROM notes WHERE id = ?1", params![id])?;
        if branch_id.is_some() {
            self.publish(StoreChange::Notes {
                branch_id,
                project_id: None,
            });
        }
        Ok(())
    }

    pub(super) fn row_to_note(row: &rusqlite::Row) -> rusqlite::Result<Note> {
        Ok(Note {
            id: row.get(0)?,
            branch_id: row.get(1)?,
            session_id: row.get(2)?,
            title: row.get(3)?,
            content: row.get(4)?,
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
            completed_at: row.get(7)?,
            suggested_next_commit_step: row.get(8)?,
            suggested_next_note_step: row.get(9)?,
            parent_project_note_id: row.get(10)?,
            subtype: row.get(11)?,
            read_at: row.get(12)?,
        })
    }
}
