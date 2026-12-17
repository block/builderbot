//! SQLite storage for Staged.
//!
//! Schema migrations are tracked with SQLite `user_version` via
//! `rusqlite_migration`. Fresh installs bootstrap from the migration
//! directory and future releases append new migrations in place. Databases
//! with user tables but no `user_version` are intentionally treated as
//! incompatible and trigger a reset-and-recreate dialog. This release is
//! the starting point for the new migration path.
//!
//! Tables: app_metadata, projects, project_repos, branches, workdirs, commits,
//! sessions, session_messages, notes, project_notes, reviews, images,
//! action_contexts, repo_actions, repo_affinities, queued_session_messages,
//! tag_groups, tags, project_tags, note_versions, session_wakeups.

pub mod models;

mod actions;
mod blocking;
mod branch_move;
mod branches;
#[cfg(test)]
pub(crate) mod call_watch;
pub(crate) mod caller;
mod checkpointer;
mod child_sessions;
mod commits;
mod connections;
mod control_grants;
mod credential_signs;
mod deferred_log;
mod diagnostics;
mod id_lists;
pub mod images;
mod independent_sessions;
mod messages;
mod migrations;
mod note_transfer;
mod note_versions;
mod notes;
mod project_activity;
mod project_notes;
mod project_repos;
mod project_search;
mod project_tags;
mod project_transfer;
mod projects;
mod queued_messages;
mod read_lane;
mod recent_repos;
pub mod repo_affinities;
pub mod repo_badges;
mod reviews;
mod session_feed;
mod session_full;
mod session_poll;
mod session_signal;
mod session_status_sql;
mod session_summary;
mod session_titles;
mod session_wakeups;
mod sessions;
mod tag_import;
mod tags;
mod thread_qos;
mod timed_lock;
mod tool_bodies;
mod tool_image_backfill;
mod tool_image_files;
mod tool_image_settle;
mod tool_image_sweep;
mod tool_images;
mod workdirs;
mod write_queue;

#[cfg(test)]
mod artifact_session_index_tests;
#[cfg(test)]
mod child_sessions_tests;
#[cfg(test)]
mod credential_signs_tests;
#[cfg(test)]
mod images_tests;
#[cfg(test)]
mod independent_sessions_feed_tests;
#[cfg(test)]
mod independent_sessions_tests;
#[cfg(test)]
mod migration_tests;
#[cfg(test)]
mod note_session_index_tests;
#[cfg(test)]
mod note_versions_tests;
#[cfg(test)]
mod project_search_index_tests;
#[cfg(test)]
mod read_lane_tests;
#[cfg(test)]
mod session_chat_activity_tests;
#[cfg(test)]
mod session_feed_tests;
#[cfg(test)]
mod session_feed_writer_tests;
#[cfg(test)]
mod session_finished_tests;
#[cfg(test)]
mod session_finished_wakeup_tests;
#[cfg(test)]
mod session_full_tests;
#[cfg(test)]
mod session_status_sql_tests;
#[cfg(test)]
mod session_summary_tests;
#[cfg(test)]
mod session_wakeups_tests;
#[cfg(test)]
mod tags_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tool_image_backfill_tests;
#[cfg(test)]
mod tool_image_settle_tests;

// Re-export all model types for backwards compatibility.
pub use blocking::{store_blocking, store_blocking_background, StoreLane};
#[cfg(test)]
pub(crate) use branch_move::STALE_PLACEMENT;
pub use branch_move::{BranchMove, RepoPlacement, WorkdirMove};
pub use child_sessions::ChildSessionInfo;
pub use control_grants::{renewed_expiry, ControlGrantRecord, CONTROL_GRANT_LIFETIME_MS};
pub use credential_signs::{CredentialRefusal, CredentialSigns, RowMark, SinceRefusal};
pub use id_lists::{check_id_count, MAX_IDS_PER_REQUEST};
pub use messages::{TranscriptWindow, CONFIG_OPTION_FALLBACK_EVENT, KEPT_WORK_NOTE_EVENT};
pub use models::*;
pub use note_transfer::{no_media_retargeted, ChildNoteMove, MediaRetarget};
pub use project_activity::ProjectActivity;
pub use project_notes::DeletedProjectNoteSessions;
pub(crate) use project_repos::is_already_attached_refusal;
pub use project_search::{ProjectSearchItem, ProjectSearchItemKind};
pub use project_transfer::{BranchLanding, BranchTransfer, ProjectTransfer};
pub use read_lane::background_reads;
pub use repo_badges::{fallback_short_name, next_hue};
pub use session_feed::{SessionDirty, SessionFeed};
pub use session_full::SessionFull;
pub use session_poll::{SessionPoll, SessionPollRequest};
pub use session_signal::SessionStatusSignal;
pub use session_summary::{SessionSummary, SummaryRow, SummaryRowsQuery};
pub use session_titles::{
    non_empty_acp_title, opens_with_staged_instructions, pending_commit_subject, review_title,
    title_echoes_input,
};
pub use session_wakeups::{
    SessionWakeup, WakeupArming, WakeupArtifactKind, WakeupMode, WakeupSnapshot, WakeupTarget,
};
pub use tag_import::{
    parse_legacy_status_options, LegacyImportOutcome, LegacyStatusOption, LegacyStatusOptions,
    LEGACY_DEFAULT_STATUSES, LEGACY_STATUS_GROUP_ID, LEGACY_STATUS_OPTIONS_KEY,
};
pub use tags::{DeleteTagGroupMode, NewTag, ProjectTag, Tag, TagColor, TagGroup, TagState};
pub use tool_bodies::{
    in_flight_tool_row_len, is_settled_tool_status, ToolBodyField, ToolCallBody,
    DEFERRED_TOOL_BODY_MIN_BYTES,
};
pub use tool_images::{is_image_mime_type, ToolImage, ToolImageField};
pub use write_queue::{Requester, RowSlot, RowWrite};

use connections::{ReadGuard, ReadPool};
use rusqlite::{Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
#[cfg(test)]
use timed_lock::TimedGuard;
use timed_lock::TimedMutex;
use tokio::sync::broadcast;

// =============================================================================
// StoreChange
// =============================================================================

/// A domain-level change published by every mutating `Store` method.
///
/// The variants speak the frontend's vocabulary (projects, branches, notes,
/// reviews, repos) — never table names. Each carries the aggregate id the
/// mutation already had in scope; secondary ids are filled best-effort and
/// may be `None`, in which case consumers fall back to a broader refetch.
///
/// Sessions are deliberately absent: what a session's rows hold reaches the
/// frontend over the session stream (`session_stream.rs`), which has its own
/// record of session writes, and session lifecycle already flows through
/// `session-status-changed` & friends, so session-family writes (sessions, messages, queued messages, session-scoped
/// images, repo actions) publish nothing here. The exception is
/// [`Store::mark_session_chat_read`], which publishes [`StoreChange::Notes`]
/// because note rows show whether their chat has unread replies.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StoreChange {
    /// A project row or its attached `project_repos` changed.
    Project { project_id: Option<String> },
    /// A branch or anything on its timeline (commits, workdir assignment,
    /// branch-attached images) changed.
    ///
    /// One publisher is outside the store: `stack::moved_on_origin` names
    /// the branches stacked on a branch that was just pushed. No row of
    /// theirs is written, but their timelines are read against where that
    /// branch is on origin.
    ///
    /// `project_id` means "this project's branch list is affected", not "this
    /// branch's current parent", so a mutation touching more than one project's
    /// list publishes once per project: a move names both the target and the
    /// source.
    Branch {
        branch_id: String,
        project_id: Option<String>,
    },
    /// A branch note or project note changed.
    Notes {
        branch_id: Option<String>,
        project_id: Option<String>,
    },
    /// A review or its comments / reviewed files / reference files changed.
    Review {
        review_id: String,
        branch_id: Option<String>,
    },
    /// Repo badges, recent repos, or repo affinities changed.
    Repos { github_repo: Option<String> },
    /// Tag groups, tags, or project tag assignments changed. No ids: the
    /// whole `TagState` is small enough to refetch every time. Deliberately
    /// not [`StoreChange::Project`], whose event reloads the project list
    /// and refetches the branches and repos of the project it names.
    Tags,
}

// =============================================================================
// Error type
// =============================================================================

#[derive(Debug)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self(e.to_string())
    }
}

/// The app version of this build, pulled from Cargo.toml at compile time.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Result of checking database compatibility.
#[derive(Debug, Clone)]
pub enum DbCompatibility {
    /// Database is compatible (or doesn't exist yet).
    Ok,
    /// Database uses an unsupported pre-versioning schema — offer to reset.
    NeedsReset {
        /// The app version that last opened this database (e.g. "0.3.0"),
        /// or "0.1.0" for pre-versioning databases.
        db_app_version: String,
    },
    /// Database was written by a *newer* schema — user should update the app.
    TooNew {
        /// The app version that last opened this database.
        db_app_version: String,
    },
}

/// Check whether an existing database file is compatible with this build.
///
/// Returns [`DbCompatibility::Ok`] if the file doesn't exist (fresh DB),
/// is empty, or has a `user_version` schema that this build can migrate
/// from. Returns [`DbCompatibility::NeedsReset`] for populated databases
/// with no `user_version`, including databases created before this
/// migration system landed, or [`DbCompatibility::TooNew`] for newer ones.
///
/// This opens a temporary read-only connection and closes it before
/// returning — it does **not** create a `Store`.
pub fn check_db_compatibility(path: &Path) -> Result<DbCompatibility, String> {
    if !path.exists() {
        return Ok(DbCompatibility::Ok);
    }

    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("Cannot open database: {e}"))?;

    let user_table_count = || {
        conn.query_row(
            "SELECT COUNT(*)
             FROM sqlite_master
             WHERE type = 'table'
               AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get::<_, i64>(0),
        )
    };

    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| format!("Cannot read schema version: {e}"))?;

    let has_app_metadata = conn
        .query_row(
            "SELECT COUNT(*)
             FROM sqlite_master
             WHERE type = 'table' AND name = 'app_metadata'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);

    let db_app_version = if has_app_metadata {
        conn.query_row(
            "SELECT app_version FROM app_metadata WHERE id = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("Cannot read app metadata: {e}"))?
    } else {
        None
    }
    .unwrap_or_else(|| "0.1.0".to_string());
    let user_table_count = user_table_count().unwrap_or(0);

    if user_version == 0 {
        if user_table_count == 0 {
            return Ok(DbCompatibility::Ok);
        }
        // Cut over to the new migration system here: any populated database
        // that never wrote `user_version` must be reset before continuing.
        return Ok(DbCompatibility::NeedsReset { db_app_version });
    }

    if user_table_count == 0 {
        return Ok(DbCompatibility::NeedsReset { db_app_version });
    }

    let pending = migrations::pending_migrations(&conn)
        .map_err(|e| format!("Cannot evaluate database migrations: {e}"))?;
    if pending < 0 {
        Ok(DbCompatibility::TooNew { db_app_version })
    } else if user_version > 0 {
        Ok(DbCompatibility::Ok)
    } else {
        Ok(DbCompatibility::NeedsReset { db_app_version })
    }
}

/// Remove a database file, its WAL/SHM companions, and the directory of
/// tool image files its rows named (see `tool_image_files`).
pub fn remove_db_files(path: &Path) -> Result<(), StoreError> {
    for suffix in &["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{}", path.display(), suffix));
        if p.exists() {
            std::fs::remove_file(&p)
                .map_err(|e| StoreError(format!("Failed to remove {}: {e}", p.display())))?;
        }
    }
    let images = tool_image_files::dir_path(path);
    if images.exists() {
        std::fs::remove_dir_all(&images)
            .map_err(|e| StoreError(format!("Failed to remove {}: {e}", images.display())))?;
    }
    Ok(())
}

// =============================================================================
// ResolvedSession
// =============================================================================

/// Session metadata resolved from an optional session ID.
///
/// Returned by [`Store::resolve_session_status`] to avoid an unwieldy
/// positional tuple.
#[derive(Debug, Default)]
pub struct ResolvedSession {
    pub session_id: Option<String>,
    pub status: Option<String>,
    pub completion_reason: Option<String>,
    /// The session's `error_message`, when it ended in one. Timeline rows
    /// read it to tell a detached remote note session the sweep is still
    /// polling from one it gave up on (see `docs/note-delivery.md`).
    pub error_message: Option<String>,
    pub rate_limit_resets_at: Option<String>,
    pub rate_limit_kind: Option<String>,
    /// The session's [`Session::will_auto_resume`]. False with no session.
    pub will_auto_resume: bool,
    pub provider: Option<String>,
    /// Latest ACP-provided session title, if the agent pushed one.
    pub acp_title: Option<String>,
    /// Where an independent commit session is in its life; `None` for every
    /// other session.
    pub independent_phase: Option<IndependentPhase>,
}

// =============================================================================
// Store
// =============================================================================

pub struct Store {
    /// The write connection, behind a lock that logs slow waits and holds
    /// (see [`timed_lock`]). Every write and every read that decides a write
    /// runs here. Shared with the writer thread's view of the store (see
    /// [`write_queue`]).
    conn: Arc<TimedMutex<Connection>>,
    /// Read-only connections for plain reads (see [`connections`]), each
    /// behind its own timed lock. Empty when the database is not in WAL mode;
    /// reads then take `conn`.
    readers: Arc<ReadPool>,
    /// Change feed for mutating methods. `None` (the default, and what unit
    /// tests get) makes every publish a no-op; the app wires a sender in at
    /// construction so a task above the Tauri boundary can forward changes
    /// to all windows and web clients.
    change_tx: Option<broadcast::Sender<StoreChange>>,
    /// Feed of session-family writes, which the change feed leaves out.
    /// `None` (the default) makes every mark a no-op, and an attached feed
    /// records nothing until its consumer activates it.
    session_feed: Option<Arc<SessionFeed>>,
    /// Raised when a session's status changes, for a backend consumer (see
    /// [`session_signal`]). Always present: raising it with nobody waiting
    /// costs an atomic add.
    status_signal: Arc<SessionStatusSignal>,
    /// Session-thread writes queued for the writer thread (see
    /// [`write_queue`]); started on the first one. `None` inside if the
    /// thread could not be started.
    writes: OnceLock<Option<write_queue::WriteQueue>>,
    /// This is the writer thread's own view of the store: queued writes run
    /// in place.
    is_writer_view: bool,
    /// Where settled tool rows keep their images (see `tool_image_settle`):
    /// a directory beside the database file, named after it.
    tool_image_dir: Option<tool_image_files::ToolImageDir>,
    /// The sweep for image files a delete left unused, which runs on a
    /// thread of its own (see `tool_image_sweep`). Shared with every view
    /// of the store.
    image_sweep: Arc<tool_image_sweep::ImageSweep>,
    /// The write connection's checkpoints (see [`checkpointer`]), for
    /// tests to watch. The connection owns the checkpoint thread; this
    /// keeps nothing alive.
    #[cfg(test)]
    checkpoints: Arc<checkpointer::Checkpoints>,
    /// The directory a test store's database lives in, removed with it.
    /// Last, so it goes after the connections close.
    #[cfg(test)]
    temp_dir: Option<tempfile::TempDir>,
}

impl Store {
    /// Open (or create) the database at the given path.
    ///
    /// The caller should check compatibility first with
    /// [`check_db_compatibility`] — this method does not validate
    /// an existing schema.
    ///
    /// Opens the write connection, brings the schema up to date on it, then
    /// opens the read-only connections (see [`connections`]).
    pub fn new(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        // Before anything can be slow, and with no connection held: slow
        // reports say how late this thread has been waking.
        diagnostics::heartbeat::start();
        let mut conn = Connection::open(path)?;
        let writer = connections::configure_writer(&mut conn)?;
        let wal = writer.wal;
        let conn = TimedMutex::new(conn, "the write connection")
            .counting_pages_read(connections::pages_read)
            .recovering_from_poison(connections::recover_writer);
        // One watch for the store's reads and writes (see `call_watch`).
        #[cfg(test)]
        let watch = Arc::new(call_watch::CallWatch::default());
        #[cfg(test)]
        let conn = conn.watched_by(Arc::clone(&watch));
        #[cfg(feature = "perf-harness")]
        let conn = conn.recording_perf_metrics();
        let mut store = Self {
            conn: Arc::new(conn),
            readers: Arc::new(ReadPool::empty()),
            change_tx: None,
            session_feed: None,
            status_signal: Arc::new(SessionStatusSignal::default()),
            writes: OnceLock::new(),
            is_writer_view: false,
            tool_image_dir: tool_image_files::ToolImageDir::beside(path),
            image_sweep: Arc::default(),
            #[cfg(test)]
            checkpoints: writer.checkpoints,
            #[cfg(test)]
            temp_dir: None,
        };
        store.init_schema()?;
        if wal {
            let readers = ReadPool::open(path, connections::READERS);
            #[cfg(test)]
            let readers = readers.watched_by(watch);
            store.readers = Arc::new(readers);
        } else {
            log::warn!("The store database is not in WAL mode; reads share the write connection");
        }
        diagnostics::database::log_size(path, &store.conn.lock().unwrap());
        Ok(store)
    }

    /// Attach the change feed sender. Keeps `Store` Tauri-agnostic: it only
    /// knows it publishes [`StoreChange`]s, not who listens.
    ///
    /// Call it before the first queued write: the writer thread's view of
    /// the store copies the sender when the queue starts.
    pub fn with_change_sender(mut self, tx: broadcast::Sender<StoreChange>) -> Self {
        self.change_tx = Some(tx);
        self
    }

    /// Attach the session feed. The caller keeps its own handle to drain it.
    ///
    /// Like [`Self::with_change_sender`], call it before the first queued
    /// write: the writer thread's view copies the feed when the queue starts.
    pub fn with_session_feed(mut self, feed: Arc<SessionFeed>) -> Self {
        self.session_feed = Some(feed);
        self
    }

    /// A fresh database for testing, in its own temporary directory that
    /// goes with the store.
    ///
    /// File-backed, not `:memory:`: an in-memory database has no WAL, so it
    /// would get no readers and tests would never run a read on one. Shared
    /// cache would give it readers, but with table locks that fail a read
    /// outright while a write is open, which the app never sees.
    #[cfg(test)]
    pub fn in_memory() -> Result<Self, StoreError> {
        let dir = tempfile::tempdir()
            .map_err(|e| StoreError(format!("Couldn't create a test database directory: {e}")))?;
        let mut store = Self::new(dir.path().join("staged.db"))?;
        assert!(
            store.readers.len() > 0,
            "a test store should have read-only connections"
        );
        store.temp_dir = Some(dir);
        Ok(store)
    }

    /// Holds the write connection as a long write does, for tests of what
    /// must not wait on it.
    #[cfg(test)]
    pub(crate) fn hold_connection(&self) -> TimedGuard<'_, Connection> {
        self.conn.lock().unwrap()
    }

    /// How many threads are waiting for the write connection right now,
    /// for tests that need another thread to have reached it.
    #[cfg(test)]
    pub(crate) fn connection_waiters(&self) -> usize {
        self.conn.waiting()
    }

    /// Holds every read-only connection as long reads do, for tests of what
    /// must not wait on them.
    #[cfg(test)]
    pub(crate) fn hold_readers(&self) -> Vec<connections::PooledReader<'_>> {
        (0..self.readers.len())
            .map(|_| self.readers.checkout().expect("the pool has readers"))
            .collect()
    }

    /// Record every call made on this store's connections, by any view of
    /// it and on any thread, until the watcher is dropped: which store
    /// method, on what kind of thread, in which lane. For tests of code
    /// that must keep its store work off the runtime's workers or in the
    /// background lane.
    #[cfg(test)]
    pub(crate) fn watch_calls(&self) -> call_watch::CallWatcher {
        call_watch::CallWatcher::start(Arc::clone(self.readers.watch()))
    }

    /// A connection for a plain read: a read-only one when the store has
    /// them, so the read neither waits behind writes nor holds them up;
    /// otherwise the write connection. Its statements share one snapshot
    /// until the guard drops. Not for a read that decides a write (see
    /// [`connections`]).
    ///
    /// A read made inside [`background_reads`] takes a reader only while
    /// its lane has room (see [`read_lane`]).
    ///
    /// On the writer thread's view of the store the read takes the write
    /// connection, never a reader. Every queued write waits behind the job
    /// the writer thread is on, so a job that waited for a reader made the
    /// whole queue wait for whatever held the readers: 17 s in one log,
    /// behind four polls. The write connection is the one the thread takes
    /// for its writes anyway, and it shows the same committed state. What
    /// a job must not do, on either connection, is use the store while it
    /// holds one: on this view that is now the same lock twice, which
    /// [`timed_lock`] turns into a panic.
    #[track_caller]
    pub(crate) fn read_conn(&self) -> ReadGuard<'_> {
        let reader = if self.is_writer_view {
            None
        } else {
            self.readers.checkout()
        };
        let conn = match reader {
            Some(reader) => connections::ReadConn::Reader(reader),
            None => connections::ReadConn::Writer(self.conn.lock().unwrap()),
        };
        ReadGuard::begin(conn)
    }

    /// Publish a change to the feed, if one is attached.
    ///
    /// Never blocks and never fails the mutation: a send error just means
    /// nobody is listening right now.
    pub(crate) fn publish(&self, change: StoreChange) {
        if let Some(tx) = &self.change_tx {
            let _ = tx.send(change);
        }
    }

    /// Like [`Store::publish`] but lazy — `make` (and any payload-enrichment
    /// query inside it) only runs when a change feed is attached.
    pub(crate) fn publish_with(&self, make: impl FnOnce() -> StoreChange) {
        if let Some(tx) = &self.change_tx {
            let _ = tx.send(make());
        }
    }

    /// Best-effort single-id lookup for change payload enrichment.
    ///
    /// `sql` must select exactly one (possibly NULL) TEXT column keyed by
    /// `?1`. Returns `None` on any miss or error — a missing secondary id
    /// degrades to a broader frontend refetch, never a failed write.
    pub(crate) fn lookup_id(conn: &Connection, sql: &str, key: &str) -> Option<String> {
        conn.query_row(sql, [key], |row| row.get::<_, Option<String>>(0))
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    /// A branch's `project_id`, for [`StoreChange::Branch`] payload
    /// enrichment from modules that only hold the branch id.
    pub(crate) fn branch_project_id(conn: &Connection, branch_id: &str) -> Option<String> {
        Self::lookup_id(
            conn,
            "SELECT project_id FROM branches WHERE id = ?1",
            branch_id,
        )
    }

    /// Resolve an optional session_id into its associated metadata.
    ///
    /// Returns a default (all-`None`) [`ResolvedSession`] when `session_id` is
    /// `None`, otherwise looks up the session and populates its status,
    /// completion reason, and provider.
    pub fn resolve_session_status(&self, session_id: Option<&str>) -> ResolvedSession {
        match session_id {
            Some(sid) => {
                let session = self.get_session(sid).ok().flatten();
                ResolvedSession {
                    session_id: Some(sid.to_string()),
                    status: session.as_ref().map(|s| s.status.as_str().to_string()),
                    completion_reason: session
                        .as_ref()
                        .and_then(|s| s.completion_reason.as_ref().map(|r| r.as_str().to_string())),
                    error_message: session.as_ref().and_then(|s| s.error_message.clone()),
                    rate_limit_resets_at: session
                        .as_ref()
                        .and_then(|s| s.rate_limit_resets_at.clone()),
                    rate_limit_kind: session.as_ref().and_then(|s| s.rate_limit_kind.clone()),
                    will_auto_resume: session.as_ref().is_some_and(|s| s.will_auto_resume),
                    provider: session.as_ref().and_then(|s| s.provider.clone()),
                    acp_title: session.as_ref().and_then(|s| s.acp_title.clone()),
                    independent_phase: session.as_ref().and_then(|s| s.independent_phase),
                }
            }
            None => ResolvedSession::default(),
        }
    }

    fn init_schema(&self) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().unwrap();
        migrations::initialize(&mut conn)
    }
}

// =============================================================================
// Helpers
// =============================================================================

/// Current timestamp in milliseconds.
pub fn now_timestamp() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
