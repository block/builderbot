use rusqlite::{params, Connection};
use uuid::Uuid;

use super::{check_db_compatibility, migrations, remove_db_files, DbCompatibility, Store};

pub(super) fn temp_db_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("staged-store-{name}-{}.db", Uuid::new_v4()))
}

pub(super) fn cleanup_db(path: &std::path::Path) {
    remove_db_files(path).unwrap();
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1
            FROM sqlite_master
            WHERE type = 'table' AND name = ?1
        )",
        params![table],
        |row| row.get::<_, i64>(0),
    )
    .unwrap()
        == 1
}

fn index_exists(conn: &Connection, index: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1
            FROM sqlite_master
            WHERE type = 'index' AND name = ?1
        )",
        params![index],
        |row| row.get::<_, i64>(0),
    )
    .unwrap()
        == 1
}

fn trigger_exists(conn: &Connection, trigger: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = ?1
         )",
        [trigger],
        |row| row.get::<_, i64>(0),
    )
    .unwrap()
        != 0
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    columns.iter().any(|name| name == column)
}

/// Add whichever of the tables migration 0041 recreates its artifact-delete
/// triggers on a minimal old schema leaves out, so the run reaches the
/// migration a test is about.
fn add_trigger_tables(conn: &Connection) {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS commits (session_id TEXT);
        CREATE TABLE IF NOT EXISTS notes (session_id TEXT);
        CREATE TABLE IF NOT EXISTS reviews (session_id TEXT);
        CREATE TABLE IF NOT EXISTS project_notes (session_id TEXT);
        CREATE TABLE IF NOT EXISTS images (session_id TEXT);
        ",
    )
    .unwrap();
}

/// Give a minimal old schema the `session_messages.image_ids` column that
/// migration 0049 indexes, whether or not the test built the table.
fn add_message_image_ids(conn: &Connection) {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_messages (id INTEGER PRIMARY KEY AUTOINCREMENT);",
    )
    .unwrap();
    if !column_exists(conn, "session_messages", "image_ids") {
        conn.execute_batch("ALTER TABLE session_messages ADD COLUMN image_ids TEXT DEFAULT NULL;")
            .unwrap();
    }
}

/// Give a minimal old schema the two `sessions` columns that migration 0052
/// indexes, whether or not the test built the table. Every schema these tests
/// start from is past 0006, which added `completion_reason`. Migration 0057
/// adds its columns to the same table.
fn add_session_status_columns(conn: &Connection) {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY);")
        .unwrap();
    for column in ["status", "completion_reason"] {
        if !column_exists(conn, "sessions", column) {
            conn.execute_batch(&format!("ALTER TABLE sessions ADD COLUMN {column} TEXT;"))
                .unwrap();
        }
    }
}

/// Give a minimal old schema the `session_id` column that migration 0056
/// indexes in `notes` and in `project_notes`, whether or not the test built
/// the tables.
fn add_note_session_columns(conn: &Connection) {
    for table in ["notes", "project_notes"] {
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (id TEXT PRIMARY KEY);"
        ))
        .unwrap();
        if !column_exists(conn, table, "session_id") {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN session_id TEXT;"))
                .unwrap();
        }
    }
}

/// Give a minimal old schema the columns that migration 0058 indexes in
/// `notes`, `project_notes` and `reviews`, whether or not the test built the
/// tables.
fn add_search_index_columns(conn: &Connection) {
    for (table, parent) in [
        ("notes", "branch_id"),
        ("project_notes", "project_id"),
        ("reviews", "branch_id"),
    ] {
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (id TEXT PRIMARY KEY);"
        ))
        .unwrap();
        for (column, kind) in [
            ("id", "TEXT"),
            (parent, "TEXT"),
            ("updated_at", "INTEGER"),
            ("title", "TEXT"),
        ] {
            if !column_exists(conn, table, column) {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind};"))
                    .unwrap();
            }
        }
    }
}

/// Give a minimal old schema the `session_id` column that migration 0059
/// indexes in `commits` and `reviews`, whether or not the test built the
/// tables.
fn add_artifact_session_columns(conn: &Connection) {
    for table in ["commits", "reviews"] {
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (id TEXT PRIMARY KEY);"
        ))
        .unwrap();
        if !column_exists(conn, table, "session_id") {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN session_id TEXT;"))
                .unwrap();
        }
    }
}

/// Give a minimal old schema what migration 0060 reads in `sessions`,
/// `project_notes` and `session_wakeups`: the columns its backfill, index
/// and trigger name, and the wake-up table they ask. Each is added only when
/// the schema is past the migration that would add it and the test did not
/// build it, so that migration still finds it missing when the test starts
/// before it.
fn add_session_finish_columns(conn: &Connection) {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    conn.execute_batch("CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY);")
        .unwrap();
    // The column, its type, and the migration that adds it.
    for (column, kind, added_by) in [
        ("status", "TEXT", 1),
        ("updated_at", "INTEGER", 1),
        ("completion_reason", "TEXT", 6),
        ("branch_id", "TEXT", 22),
        ("parent_session_id", "TEXT", 36),
    ] {
        if version >= added_by && !column_exists(conn, "sessions", column) {
            conn.execute_batch(&format!("ALTER TABLE sessions ADD COLUMN {column} {kind};"))
                .unwrap();
        }
    }
    // Both columns the backfill reads a project session's project through
    // are in the baseline.
    if version >= 1 {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS project_notes (id TEXT PRIMARY KEY);")
            .unwrap();
        for column in ["project_id", "session_id"] {
            if !column_exists(conn, "project_notes", column) {
                conn.execute_batch(&format!(
                    "ALTER TABLE project_notes ADD COLUMN {column} TEXT;"
                ))
                .unwrap();
            }
        }
    }
    if version >= 55 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_wakeups (session_id TEXT PRIMARY KEY);",
        )
        .unwrap();
    }
}

/// Give a minimal old schema what migration 0061 copies `branches.head_repo`
/// from: `branches.project_repo_id` and `project_repos.head_repo`, whether or
/// not the test built the tables.
fn add_branch_head_repo_source(conn: &Connection) {
    for (table, column) in [
        ("branches", "project_repo_id"),
        ("project_repos", "head_repo"),
    ] {
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (id TEXT PRIMARY KEY);"
        ))
        .unwrap();
        if !column_exists(conn, table, column) {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT;"))
                .unwrap();
        }
    }
}

/// Give a minimal old schema the `projects` table that migration 0050 adds
/// `created_by` to, when the test did not build one.
fn add_projects_table(conn: &Connection) {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS projects (id TEXT PRIMARY KEY);")
        .unwrap();
}

/// Give a minimal old schema the two note tables that migration 0051 hangs
/// its version-cleanup triggers on, when the test did not build them.
fn add_note_tables(conn: &Connection) {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS notes (id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS project_notes (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
}

#[test]
fn test_migration_registry_is_valid() {
    migrations::validate().unwrap();
}

#[test]
fn test_check_db_compatibility_requires_reset_for_unversioned_db_with_tables() {
    let path = temp_db_path("compat-unversioned");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    drop(conn);

    let compat = check_db_compatibility(&path).unwrap();
    match compat {
        DbCompatibility::NeedsReset { db_app_version } => {
            assert_eq!(db_app_version, "0.2.9");
        }
        other => panic!("expected reset for unversioned database, got {other:?}"),
    }

    cleanup_db(&path);
}

#[test]
fn test_check_db_compatibility_requires_reset_for_pre_migration_db() {
    let path = temp_db_path("compat-pre-migration");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        CREATE TABLE schema_version (
            version     INTEGER NOT NULL,
            app_version TEXT
        );
        INSERT INTO schema_version (version, app_version) VALUES (22, '0.2.9');
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    drop(conn);

    let compat = check_db_compatibility(&path).unwrap();
    match compat {
        DbCompatibility::NeedsReset { db_app_version } => {
            assert_eq!(db_app_version, "0.1.0");
        }
        other => panic!("expected reset for pre-migration database, got {other:?}"),
    }

    cleanup_db(&path);
}

#[test]
fn test_check_db_compatibility_detects_newer_schema_version() {
    let path = temp_db_path("compat-too-new");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 999;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '9.9.9');
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    drop(conn);

    let compat = check_db_compatibility(&path).unwrap();
    match compat {
        DbCompatibility::TooNew { db_app_version } => {
            assert_eq!(db_app_version, "9.9.9");
        }
        other => panic!("expected too-new database, got {other:?}"),
    }

    cleanup_db(&path);
}

#[test]
fn test_store_bootstraps_fresh_database_with_baseline_migration() {
    let path = temp_db_path("bootstrap");
    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    let app_version: String = conn
        .query_row(
            "SELECT app_version FROM app_metadata WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert_eq!(version, 61);
    assert_eq!(app_version, super::APP_VERSION);
    assert!(table_exists(&conn, "projects"));
    assert!(table_exists(&conn, "project_notes"));
    assert!(table_exists(&conn, "images"));
    assert!(table_exists(&conn, "queued_session_messages"));
    assert!(column_exists(&conn, "comments", "note_session_id"));
    assert!(column_exists(&conn, "comments", "commit_session_id"));
    assert!(column_exists(
        &conn,
        "session_messages",
        "acp_agent_capabilities"
    ));
    assert!(column_exists(&conn, "sessions", "acp_config_selection"));
    assert!(column_exists(&conn, "sessions", "acp_title"));
    assert!(column_exists(&conn, "sessions", "branch_id"));
    assert!(column_exists(&conn, "sessions", "completion_effects_at"));
    assert!(column_exists(&conn, "sessions", "parent_session_id"));
    assert!(column_exists(&conn, "sessions", "pre_head_sha"));
    assert!(column_exists(&conn, "sessions", "blox_command_id"));
    assert!(column_exists(&conn, "sessions", "started_by"));
    assert!(table_exists(&conn, "control_grants"));
    assert!(column_exists(&conn, "notes", "parent_project_note_id"));
    assert!(!column_exists(&conn, "reviews", "is_auto"));
    assert!(column_exists(&conn, "repo_actions", "pinned"));
    assert!(column_exists(&conn, "repo_actions", "icon"));
    assert!(!column_exists(&conn, "repo_actions", "auto_commit"));
    assert!(column_exists(&conn, "session_messages", "acp_origin"));
    // Frozen since tags (0045): nothing reads or writes it except the one-shot
    // legacy import, but it stays as a recovery source.
    assert!(column_exists(&conn, "projects", "status_override"));
    assert!(column_exists(&conn, "images", "width"));
    assert!(column_exists(&conn, "images", "height"));
    assert!(column_exists(&conn, "images", "density"));
    assert!(column_exists(&conn, "branches", "pr_title"));
    assert!(table_exists(&conn, "tag_groups"));
    assert!(table_exists(&conn, "tags"));
    assert!(table_exists(&conn, "project_tags"));
    assert!(index_exists(&conn, "idx_tag_groups_name"));
    assert!(index_exists(&conn, "idx_tag_groups_icon"));
    assert!(index_exists(&conn, "idx_tags_scope_name"));
    // 0046: a group's board can be pinned to the sidebar.
    assert!(column_exists(&conn, "tag_groups", "show_in_sidebar"));
    // The legacy status import's marker, until the app runs the import.
    assert!(table_exists(&conn, "legacy_project_status_import"));
    let marker_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM legacy_project_status_import WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(marker_rows, 1);
    assert!(column_exists(&conn, "sessions", "provider_metadata"));
    assert!(column_exists(&conn, "sessions", "rate_limit_resets_at"));
    assert!(column_exists(&conn, "sessions", "rate_limit_kind"));
    // 0049: the chat image-reference check reads this instead of the table.
    assert!(index_exists(&conn, "idx_session_messages_image_ids"));
    super::images_tests::assert_chat_reference_check_reads_the_index(&conn);
    // 0052: the background session polls read this instead of the table.
    assert!(index_exists(&conn, "idx_sessions_status"));
    super::session_status_sql_tests::assert_status_reads_use_the_index(&conn);
    // 0053: where a settled tool row's images are, once they are in files.
    assert!(table_exists(&conn, "tool_images"));
    assert!(index_exists(&conn, "idx_tool_images_hash"));
    // 0054: where the move of older rows' images to files has got to.
    assert!(column_exists(
        &conn,
        "app_metadata",
        "tool_image_backfill_cursor"
    ));
    // 0055: a session's request to be started again when other sessions end.
    assert!(table_exists(&conn, "session_wakeups"));
    // 0056: a session's note is found by these instead of reading the table.
    assert!(index_exists(&conn, "idx_notes_session"));
    assert!(index_exists(&conn, "idx_project_notes_session"));
    super::note_session_index_tests::assert_note_session_reads_use_the_index(&conn);
    // 0057: the mode and base commit of an independent commit session.
    assert!(column_exists(&conn, "sessions", "independent_phase"));
    assert!(column_exists(&conn, "sessions", "independent_base_sha"));
    // 0058: project search reads its titles from these instead of the tables.
    assert!(index_exists(&conn, "idx_notes_search"));
    assert!(index_exists(&conn, "idx_project_notes_search"));
    assert!(index_exists(&conn, "idx_reviews_search"));
    super::project_search_index_tests::assert_project_search_reads_use_the_covering_indexes(&conn);
    // 0059: a session's commit and review are found through these, and the
    // child-session read builds no index of its own.
    assert!(index_exists(&conn, "idx_commits_session"));
    assert!(index_exists(&conn, "idx_reviews_session"));
    super::artifact_session_index_tests::assert_child_session_reads_use_the_session_indexes(&conn);
    super::artifact_session_index_tests::assert_artifact_session_reads_use_the_index(&conn);
    // 0060: when a session last finished, stamped by a trigger, and the
    // index the project activity read is answered from.
    assert!(column_exists(&conn, "sessions", "finished_at"));
    assert!(index_exists(&conn, "idx_sessions_finished"));
    assert!(trigger_exists(&conn, "trg_stamp_session_finished_at"));
    // 0061: the fork a pull request's head lives in is recorded per branch.
    assert!(column_exists(&conn, "branches", "head_repo"));

    let trigger_count: i64 = conn
        .query_row(
            "SELECT COUNT(*)
             FROM sqlite_master
             WHERE type = 'trigger'
               AND name LIKE 'trg_cleanup_session_after_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(trigger_count, 5);

    cleanup_db(&path);
}

#[test]
fn test_store_repairs_github_comment_tracking_user_version() {
    let path = temp_db_path("github-comment-tracking-repair");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 12;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the tables 0032 and 0033 add columns to.
        CREATE TABLE projects (id TEXT PRIMARY KEY);
        CREATE TABLE images (id TEXT PRIMARY KEY);
        -- `status` and `updated_at` predate every migration below; they are
        -- spelled out because the 0023 backfill reads them.
        CREATE TABLE sessions (
            id         TEXT PRIMARY KEY,
            status     TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE session_messages (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id  TEXT NOT NULL,
            role        TEXT NOT NULL,
            content     TEXT NOT NULL,
            created_at  INTEGER NOT NULL,
            image_ids   TEXT DEFAULT NULL
        );
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, session_id TEXT, updated_at INTEGER NOT NULL, completed_at INTEGER);
        -- Only the columns 0038 adds to and the 0039 repair reads.
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        -- Only the table/column the 0026 auto-review cleanup targets.
        CREATE TABLE reviews (
            id         TEXT PRIMARY KEY,
            branch_id  TEXT,
            session_id TEXT,
            is_auto    INTEGER NOT NULL DEFAULT 0
        );
        -- Only the table/columns the 0034 backfill joins.
        CREATE TABLE commits (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        -- The parent of the `sessions.branch_id` key 0022 adds, which the 0034
        -- backfill writes, with the `project_id` the 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        CREATE TABLE repo_badges (
            github_repo TEXT NOT NULL,
            subpath     TEXT NOT NULL DEFAULT '',
            short_name  TEXT NOT NULL,
            hue         REAL NOT NULL,
            created_at  INTEGER NOT NULL,
            PRIMARY KEY (github_repo, subpath)
        );
        CREATE TABLE comments (
            id                    TEXT PRIMARY KEY,
            github_comment_id     INTEGER,
            github_comment_type   TEXT,
            github_comment_stale  INTEGER NOT NULL DEFAULT 0
        );
        -- Only the columns the 0024 and 0028 backfills read and the 0030 drop
        -- targets; the rest of the real tables predates every migration below.
        CREATE TABLE action_contexts (
            id                 TEXT PRIMARY KEY,
            detecting_actions  INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE repo_actions (
            id          TEXT PRIMARY KEY,
            context_id  TEXT NOT NULL,
            action_type TEXT NOT NULL,
            sort_order  INTEGER NOT NULL,
            created_at  INTEGER NOT NULL,
            auto_commit INTEGER NOT NULL DEFAULT 0
        );
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "sessions", "pipeline"));
    assert!(column_exists(&conn, "sessions", "acp_config_selection"));
    assert!(column_exists(&conn, "sessions", "acp_title"));
    assert!(column_exists(&conn, "sessions", "branch_id"));
    assert!(column_exists(&conn, "sessions", "completion_effects_at"));
    assert!(column_exists(&conn, "sessions", "provider_metadata"));
    assert!(column_exists(&conn, "sessions", "rate_limit_resets_at"));
    assert!(column_exists(&conn, "sessions", "rate_limit_kind"));
    assert!(column_exists(
        &conn,
        "session_messages",
        "acp_agent_capabilities"
    ));
    assert!(table_exists(&conn, "queued_session_messages"));
    assert!(column_exists(&conn, "session_messages", "acp_origin"));

    cleanup_db(&path);
}

#[test]
fn test_store_repairs_pipeline_user_version() {
    let path = temp_db_path("pipeline-version-repair");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 13;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the tables 0032 and 0033 add columns to.
        CREATE TABLE projects (id TEXT PRIMARY KEY);
        CREATE TABLE images (id TEXT PRIMARY KEY);
        CREATE TABLE sessions (
            id         TEXT PRIMARY KEY,
            status     TEXT NOT NULL,
            pipeline   TEXT,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE session_messages (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id  TEXT NOT NULL,
            role        TEXT NOT NULL,
            content     TEXT NOT NULL,
            created_at  INTEGER NOT NULL,
            image_ids   TEXT DEFAULT NULL
        );
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, session_id TEXT, updated_at INTEGER NOT NULL, completed_at INTEGER);
        -- Only the columns 0038 adds to and the 0039 repair reads.
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        -- Only the table/column the 0026 auto-review cleanup targets.
        CREATE TABLE reviews (
            id         TEXT PRIMARY KEY,
            branch_id  TEXT,
            session_id TEXT,
            is_auto    INTEGER NOT NULL DEFAULT 0
        );
        -- Only the table/columns the 0034 backfill joins.
        CREATE TABLE commits (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        -- The parent of the `sessions.branch_id` key 0022 adds, which the 0034
        -- backfill writes, with the `project_id` the 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        CREATE TABLE repo_badges (
            github_repo TEXT NOT NULL,
            subpath     TEXT NOT NULL DEFAULT '',
            short_name  TEXT NOT NULL,
            hue         REAL NOT NULL,
            created_at  INTEGER NOT NULL,
            PRIMARY KEY (github_repo, subpath)
        );
        CREATE TABLE comments (id TEXT PRIMARY KEY);
        -- Only the columns the 0024 and 0028 backfills read and the 0030 drop
        -- targets; the rest of the real tables predates every migration below.
        CREATE TABLE action_contexts (
            id                 TEXT PRIMARY KEY,
            detecting_actions  INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE repo_actions (
            id          TEXT PRIMARY KEY,
            context_id  TEXT NOT NULL,
            action_type TEXT NOT NULL,
            sort_order  INTEGER NOT NULL,
            created_at  INTEGER NOT NULL,
            auto_commit INTEGER NOT NULL DEFAULT 0
        );
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "sessions", "provider_metadata"));
    assert!(column_exists(&conn, "sessions", "rate_limit_resets_at"));
    assert!(column_exists(&conn, "sessions", "rate_limit_kind"));
    assert!(column_exists(&conn, "comments", "github_comment_id"));
    assert!(column_exists(&conn, "comments", "github_comment_type"));
    assert!(column_exists(&conn, "comments", "github_comment_stale"));
    assert!(column_exists(
        &conn,
        "session_messages",
        "acp_agent_capabilities"
    ));
    assert!(table_exists(&conn, "queued_session_messages"));
    assert!(column_exists(&conn, "sessions", "acp_config_selection"));
    assert!(column_exists(&conn, "sessions", "acp_title"));
    assert!(column_exists(&conn, "sessions", "branch_id"));
    assert!(column_exists(&conn, "sessions", "completion_effects_at"));

    cleanup_db(&path);
}

#[test]
fn test_completion_effects_migration_backfills_finished_pipeline_sessions() {
    let path = temp_db_path("completion-effects-backfill");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 22;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the tables 0032 and 0033 add columns to.
        CREATE TABLE projects (id TEXT PRIMARY KEY);
        CREATE TABLE images (id TEXT PRIMARY KEY);
        -- `branch_id` is the 0022 column the 0034 backfill writes.
        CREATE TABLE sessions (
            id         TEXT PRIMARY KEY,
            status     TEXT NOT NULL,
            pipeline   TEXT,
            branch_id  TEXT,
            updated_at INTEGER NOT NULL
        );
        INSERT INTO sessions (id, status, pipeline, updated_at) VALUES
            ('completed-pipeline', 'completed', '{}', 100),
            ('running-pipeline',   'running',   '{}', 200),
            ('error-pipeline',     'error',     '{}', 300),
            ('completed-ai',       'completed', NULL, 400);
        -- Only the columns the 0024 and 0028 backfills read.
        CREATE TABLE action_contexts (
            id                 TEXT PRIMARY KEY,
            detecting_actions  INTEGER NOT NULL DEFAULT 0
        );
        -- Only the table the 0025/0027 note column adds and the 0031 backfill target.
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, session_id TEXT, updated_at INTEGER NOT NULL, completed_at INTEGER);
        -- Only the columns 0038 adds to and the 0039 repair reads.
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        -- Only the table/column the 0026 auto-review cleanup targets.
        CREATE TABLE reviews (
            id         TEXT PRIMARY KEY,
            branch_id  TEXT,
            session_id TEXT,
            is_auto    INTEGER NOT NULL DEFAULT 0
        );
        -- Only the table/columns the 0034 backfill joins.
        CREATE TABLE commits (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        -- The parent of the `sessions.branch_id` key 0022 adds, which the 0034
        -- backfill writes, with the `project_id` the 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        -- Only the columns the 0028 backfill reads and the 0030 drop targets.
        CREATE TABLE repo_actions (
            id          TEXT PRIMARY KEY,
            context_id  TEXT NOT NULL,
            action_type TEXT NOT NULL,
            sort_order  INTEGER NOT NULL,
            created_at  INTEGER NOT NULL,
            auto_commit INTEGER NOT NULL DEFAULT 0
        );
        -- Only the tables the 0029, 0042, and 0043 ALTERs target; the rest of
        -- the real tables predate every migration below.
        CREATE TABLE session_messages (id INTEGER PRIMARY KEY AUTOINCREMENT);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "sessions", "completion_effects_at"));

    let marker = |id: &str| -> Option<i64> {
        conn.query_row(
            "SELECT completion_effects_at FROM sessions WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };
    // Already-finished pipeline sessions are exactly the rows whose next resume
    // would replay their outcome effects, so they start out marked.
    assert_eq!(marker("completed-pipeline"), Some(100));
    // Still-running and failed pipeline sessions have outcomes yet to deliver.
    assert_eq!(marker("running-pipeline"), None);
    assert_eq!(marker("error-pipeline"), None);
    // Plain AI sessions never had completion side effects to begin with.
    assert_eq!(marker("completed-ai"), None);

    cleanup_db(&path);
}

#[test]
fn test_auto_review_removal_migration_deletes_auto_reviews_and_drops_flag() {
    let path = temp_db_path("auto-review-removal");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 25;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the tables 0032 and 0033 add columns to.
        CREATE TABLE projects (id TEXT PRIMARY KEY);
        CREATE TABLE images (id TEXT PRIMARY KEY);
        CREATE TABLE reviews (
            id         TEXT PRIMARY KEY,
            branch_id  TEXT,
            session_id TEXT,
            is_auto    INTEGER NOT NULL DEFAULT 0
        );
        -- Only the table/columns the 0034 backfill joins.
        CREATE TABLE commits (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        CREATE TABLE sessions (id TEXT PRIMARY KEY, branch_id TEXT);
        INSERT INTO reviews (id, is_auto) VALUES
            ('user-review', 0),
            ('auto-review', 1);
        -- Only the table the 0027 note column add and the 0031 backfill target,
        -- plus the `parent_project_note_id` (0025) the 0039 repair clears.
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, session_id TEXT, updated_at INTEGER NOT NULL, completed_at INTEGER, parent_project_note_id TEXT);
        -- Only the columns 0038 adds to and the 0039 repair reads.
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        -- Only the columns the 0028 backfill reads and the 0030 drop targets.
        CREATE TABLE repo_actions (
            id          TEXT PRIMARY KEY,
            context_id  TEXT NOT NULL,
            action_type TEXT NOT NULL,
            sort_order  INTEGER NOT NULL,
            created_at  INTEGER NOT NULL,
            auto_commit INTEGER NOT NULL DEFAULT 0
        );
        -- Only the tables the 0029, 0042, and 0043 ALTERs target; the rest of
        -- the real tables predate every migration below.
        CREATE TABLE session_messages (id INTEGER PRIMARY KEY AUTOINCREMENT);
        -- Only the table 0037 adds its column to, with the `project_id` the
        -- 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(!column_exists(&conn, "reviews", "is_auto"));

    // Reviews the removed auto-review feature created in the background are
    // deleted; user-initiated (and adopted, is_auto = 0) reviews survive.
    let ids: Vec<String> = conn
        .prepare("SELECT id FROM reviews")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(ids, vec!["user-review".to_string()]);

    cleanup_db(&path);
}

#[test]
fn test_detecting_pid_migration_clears_orphaned_detection_flags() {
    let path = temp_db_path("detecting-pid-backfill");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 23;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the tables 0032 and 0033 add columns to.
        CREATE TABLE projects (id TEXT PRIMARY KEY);
        CREATE TABLE images (id TEXT PRIMARY KEY);
        CREATE TABLE action_contexts (
            id                 TEXT PRIMARY KEY,
            detecting_actions  INTEGER NOT NULL DEFAULT 0
        );
        INSERT INTO action_contexts (id, detecting_actions) VALUES
            ('wedged', 1),
            ('idle',   0);
        -- Only the table the 0025/0027 note column adds and the 0031 backfill target.
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, session_id TEXT, updated_at INTEGER NOT NULL, completed_at INTEGER);
        -- Only the columns 0038 adds to and the 0039 repair reads.
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        -- Only the table/column the 0026 auto-review cleanup targets.
        CREATE TABLE reviews (
            id         TEXT PRIMARY KEY,
            branch_id  TEXT,
            session_id TEXT,
            is_auto    INTEGER NOT NULL DEFAULT 0
        );
        -- Only the table/columns the 0034 backfill joins.
        CREATE TABLE commits (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        CREATE TABLE sessions (id TEXT PRIMARY KEY, branch_id TEXT);
        -- Only the columns the 0028 backfill reads and the 0030 drop targets.
        CREATE TABLE repo_actions (
            id          TEXT PRIMARY KEY,
            context_id  TEXT NOT NULL,
            action_type TEXT NOT NULL,
            sort_order  INTEGER NOT NULL,
            created_at  INTEGER NOT NULL,
            auto_commit INTEGER NOT NULL DEFAULT 0
        );
        -- Only the tables the 0029, 0042, and 0043 ALTERs target; the rest of
        -- the real tables predate every migration below.
        CREATE TABLE session_messages (id INTEGER PRIMARY KEY AUTOINCREMENT);
        -- Only the table 0037 adds its column to, with the `project_id` the
        -- 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "action_contexts", "detecting_pid"));

    // No shipped build ever cleared the flag from outside the process that set
    // it, so a row arriving here with it set is orphaned by definition — and
    // rejects every detection for its repo until something clears it.
    let detecting: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM action_contexts WHERE detecting_actions = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(detecting, 0);

    cleanup_db(&path);
}

#[test]
fn test_note_migrations_backfill_subtype_and_completion_for_session_less_notes() {
    let path = temp_db_path("note-subtype-backfill");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 25;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the tables 0032 and 0033 add columns to.
        CREATE TABLE projects (id TEXT PRIMARY KEY);
        CREATE TABLE images (id TEXT PRIMARY KEY);
        CREATE TABLE notes (
            id                     TEXT PRIMARY KEY,
            branch_id              TEXT,
            session_id             TEXT,
            updated_at             INTEGER NOT NULL,
            completed_at           INTEGER,
            parent_project_note_id TEXT
        );
        INSERT INTO notes (id, session_id, updated_at, completed_at) VALUES
            ('dropped',   NULL,        100, NULL),
            ('with-body', NULL,        200,  150),
            ('agent',     'session-1', 300, NULL);
        -- Only the columns 0038 adds to and the 0039 repair reads.
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        -- Only the table/column the 0026 auto-review cleanup targets.
        CREATE TABLE reviews (
            id         TEXT PRIMARY KEY,
            branch_id  TEXT,
            session_id TEXT,
            is_auto    INTEGER NOT NULL DEFAULT 0
        );
        -- Only the table/columns the 0034 backfill joins.
        CREATE TABLE commits (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        CREATE TABLE sessions (id TEXT PRIMARY KEY, branch_id TEXT);
        -- Only the columns the 0028 backfill reads and the 0030 drop targets.
        CREATE TABLE repo_actions (
            id          TEXT PRIMARY KEY,
            context_id  TEXT NOT NULL,
            action_type TEXT NOT NULL,
            sort_order  INTEGER NOT NULL,
            created_at  INTEGER NOT NULL,
            auto_commit INTEGER NOT NULL DEFAULT 0
        );
        -- Only the tables the 0029, 0042, and 0043 ALTERs target; the rest of
        -- the real tables predate every migration below.
        CREATE TABLE session_messages (id INTEGER PRIMARY KEY AUTOINCREMENT);
        -- Only the table 0037 adds its column to, with the `project_id` the
        -- 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "notes", "subtype"));

    let subtype = |id: &str| -> Option<String> {
        conn.query_row(
            "SELECT subtype FROM notes WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };

    // Drag-dropped files and saved action output are already user-authored
    // notes with no owning session, so they become editable alongside newly
    // written ones. Notes an agent produced stay untagged.
    assert_eq!(subtype("dropped").as_deref(), Some("written"));
    assert_eq!(subtype("agent"), None);

    let completed_at = |id: &str| -> Option<i64> {
        conn.query_row(
            "SELECT completed_at FROM notes WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };

    // 0031: a session-less note is never pending, so an unset completion time
    // is backfilled from updated_at while an existing one is left alone. Only a
    // session-owned stub stays NULL — that one really may still be generating.
    assert_eq!(completed_at("dropped"), Some(100));
    assert_eq!(completed_at("with-body"), Some(150));
    assert_eq!(completed_at("agent"), None);

    cleanup_db(&path);
}

#[test]
fn test_pinned_actions_migration_pins_each_contexts_first_run_action() {
    let path = temp_db_path("pinned-actions-backfill");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 25;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the tables 0032 and 0033 add columns to.
        CREATE TABLE projects (id TEXT PRIMARY KEY);
        CREATE TABLE images (id TEXT PRIMARY KEY);
        -- Only the columns the 0028 backfill reads and the 0030 drop targets.
        CREATE TABLE repo_actions (
            id          TEXT PRIMARY KEY,
            context_id  TEXT NOT NULL,
            action_type TEXT NOT NULL,
            sort_order  INTEGER NOT NULL,
            created_at  INTEGER NOT NULL,
            auto_commit INTEGER NOT NULL DEFAULT 0
        );
        -- 'staged' is a context whose header button was the first run action;
        -- the build action ahead of it never had one, and the second run action
        -- lived in the Actions submenu. 'libs' has no run action at all.
        -- Inserted out of sort order, and with a sort_order collision on the
        -- two run actions, so the deterministic tie-break is what decides.
        INSERT INTO repo_actions (id, context_id, action_type, sort_order, created_at) VALUES
            ('staged-run-second', 'staged', 'run',   1, 300),
            ('staged-build',      'staged', 'build', 0, 100),
            ('staged-run-first',  'staged', 'run',   1, 200),
            ('libs-test',         'libs',   'test',  0, 400),
            ('libs-format',       'libs',   'format', 1, 500);
        -- Only the table/column the 0026 auto-review cleanup targets.
        CREATE TABLE reviews (
            id         TEXT PRIMARY KEY,
            branch_id  TEXT,
            session_id TEXT,
            is_auto    INTEGER NOT NULL DEFAULT 0
        );
        -- Only the table/columns the 0034 backfill joins.
        CREATE TABLE commits (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        CREATE TABLE sessions (id TEXT PRIMARY KEY, branch_id TEXT);
        -- Only the table the 0027 note column add and the 0031 backfill target,
        -- plus the `parent_project_note_id` (0025) the 0039 repair clears.
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, session_id TEXT, updated_at INTEGER NOT NULL, completed_at INTEGER, parent_project_note_id TEXT);
        -- Only the columns 0038 adds to and the 0039 repair reads.
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        -- Only the tables the 0029, 0042, and 0043 ALTERs target; the rest of
        -- the real tables predate every migration below.
        CREATE TABLE session_messages (id INTEGER PRIMARY KEY AUTOINCREMENT);
        -- Only the table 0037 adds its column to, with the `project_id` the
        -- 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "repo_actions", "pinned"));
    assert!(column_exists(&conn, "repo_actions", "icon"));

    let pinned: Vec<String> = conn
        .prepare("SELECT id FROM repo_actions WHERE pinned = 1 ORDER BY id ASC")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    // Exactly the action each context's header already promoted: the earliest
    // run action, and nothing for the context that never had one.
    assert_eq!(pinned, vec!["staged-run-first".to_string()]);

    // Nothing picks an icon on the way in — NULL is what keeps the migrated
    // button rendering as the play icon it has always shown.
    let icons: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM repo_actions WHERE icon IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(icons, 0);

    cleanup_db(&path);
}

#[test]
fn test_auto_commit_removal_migration_drops_flag_and_keeps_actions() {
    let path = temp_db_path("auto-commit-removal");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 29;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the tables 0032 and 0033 add columns to.
        CREATE TABLE projects (id TEXT PRIMARY KEY);
        CREATE TABLE images (id TEXT PRIMARY KEY);
        -- Only the column the 0030 drop targets; the rest of the real table
        -- predates it.
        CREATE TABLE repo_actions (
            id          TEXT PRIMARY KEY,
            auto_commit INTEGER NOT NULL DEFAULT 0
        );
        INSERT INTO repo_actions (id, auto_commit) VALUES
            ('format', 1),
            ('test',   0);
        -- Only the table the 0031 backfill targets, plus the
        -- `parent_project_note_id` (0025) the 0039 repair clears.
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, session_id TEXT, updated_at INTEGER NOT NULL, completed_at INTEGER, parent_project_note_id TEXT);
        -- Only the columns 0038 adds to and the 0039 repair reads.
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        -- Only the tables/columns the 0034 backfill joins.
        CREATE TABLE sessions (id TEXT PRIMARY KEY, branch_id TEXT);
        CREATE TABLE commits (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        CREATE TABLE reviews (id TEXT PRIMARY KEY, branch_id TEXT, session_id TEXT);
        -- Only the table 0037 adds its column to, with the `project_id` the
        -- 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(!column_exists(&conn, "repo_actions", "auto_commit"));

    // Only the flag goes: an action that had auto-commit enabled keeps running
    // its command, it just no longer commits afterwards.
    let ids: Vec<String> = conn
        .prepare("SELECT id FROM repo_actions ORDER BY id ASC")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(ids, vec!["format".to_string(), "test".to_string()]);

    cleanup_db(&path);
}

#[test]
fn test_session_branch_id_backfill_links_artifact_backed_sessions() {
    let path = temp_db_path("session-branch-id-backfill");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 33;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the columns the 0034 backfill reads and writes; the rest of the
        -- real tables predates it.
        CREATE TABLE sessions (id TEXT PRIMARY KEY, branch_id TEXT);
        INSERT INTO sessions (id, branch_id) VALUES
            ('commit-session',  NULL),
            ('note-session',    NULL),
            ('review-session',  NULL),
            ('push-session',    'branch-a'),
            ('project-session', NULL);
        CREATE TABLE commits (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        INSERT INTO commits (id, branch_id, session_id) VALUES ('c1', 'branch-a', 'commit-session');
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT, completed_at INTEGER, parent_project_note_id TEXT);
        INSERT INTO notes (id, branch_id, session_id) VALUES
            ('n1', 'branch-b', 'note-session'),
            ('n2', 'branch-b', NULL);
        -- Only the columns 0038 adds to and the 0039 repair reads.
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        CREATE TABLE reviews (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, session_id TEXT);
        INSERT INTO reviews (id, branch_id, session_id) VALUES ('r1', 'branch-a', 'review-session');
        -- Only the table 0037 adds its column to, with the `project_id` the
        -- 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_projects_table(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);

    let branch_of = |id: &str| -> Option<String> {
        conn.query_row(
            "SELECT branch_id FROM sessions WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };
    // Each artifact-backed session takes the branch of the row pointing at it.
    assert_eq!(branch_of("commit-session").as_deref(), Some("branch-a"));
    assert_eq!(branch_of("note-session").as_deref(), Some("branch-b"));
    assert_eq!(branch_of("review-session").as_deref(), Some("branch-a"));
    // A pipeline session that already recorded its branch is left alone.
    assert_eq!(branch_of("push-session").as_deref(), Some("branch-a"));
    // A session with no artifact is not branch work.
    assert_eq!(branch_of("project-session"), None);

    cleanup_db(&path);
}

#[test]
fn test_session_chat_read_at_migration_marks_existing_chats_read() {
    let path = temp_db_path("session-chat-read-at");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 34;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the table 0035 adds its column to.
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        INSERT INTO sessions (id) VALUES ('old-a'), ('old-b');
        -- Only the table 0037 adds its column to, with the `project_id` the
        -- 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        -- Only the tables/columns 0038 and the 0039 repair touch.
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, completed_at INTEGER, parent_project_note_id TEXT);
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_projects_table(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let migrated_from = super::now_timestamp() / 1000 * 1000;
    let store = Store::new(&path).unwrap();
    drop(store);
    let migrated_by = super::now_timestamp();

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "sessions", "chat_read_at"));

    let read_at = |id: &str| -> Option<i64> {
        conn.query_row(
            "SELECT chat_read_at FROM sessions WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };
    // Chats from before the upgrade read as read, in ms, so the upgrade lights
    // no unread dots.
    for id in ["old-a", "old-b"] {
        let at = read_at(id).unwrap();
        assert!((migrated_from..=migrated_by).contains(&at), "{id}: {at}");
    }
    // A session created afterwards has not been read.
    conn.execute("INSERT INTO sessions (id) VALUES ('new')", [])
        .unwrap();
    assert_eq!(read_at("new"), None);

    cleanup_db(&path);
}

#[test]
fn test_pr_title_migration_adds_an_empty_title_to_existing_branches() {
    let path = temp_db_path("pr-title");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 36;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the table 0037 adds its column to, with the `project_id` the
        -- 0039 repair joins on.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT, pr_number INTEGER);
        INSERT INTO branches (id, pr_number) VALUES ('with-pr', 123), ('no-pr', NULL);
        -- Only the tables/columns 0038 and the 0039 repair touch.
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, completed_at INTEGER, parent_project_note_id TEXT);
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        -- The table 0040 adds its columns to.
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_projects_table(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "branches", "pr_title"));

    // No backfill: a linked PR's title arrives with the next status poll.
    let untitled: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM branches WHERE pr_title IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(untitled, 2);

    cleanup_db(&path);
}

#[test]
fn test_note_read_at_migration_marks_landed_notes_read() {
    let path = temp_db_path("note-read-at");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 37;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the tables 0038 adds its column to, with the columns the 0039
        -- repair reads and writes.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT, completed_at INTEGER, parent_project_note_id TEXT);
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT, completed_at INTEGER);
        INSERT INTO notes (id, completed_at) VALUES ('landed', 1000), ('writing', NULL);
        INSERT INTO project_notes (id, completed_at) VALUES ('landed', 2000), ('writing', NULL);
        -- The table 0040 adds its columns to.
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_projects_table(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);

    for (table, landed_at) in [("notes", 1000), ("project_notes", 2000)] {
        assert!(column_exists(&conn, table, "read_at"));
        let read_at = |id: &str| -> Option<i64> {
            conn.query_row(
                &format!("SELECT read_at FROM {table} WHERE id = ?1"),
                params![id],
                |row| row.get(0),
            )
            .unwrap()
        };
        // Notes from before the upgrade read as read, so it lights no dots.
        assert_eq!(read_at("landed"), Some(landed_at), "{table}");
        // One still being written reads as unread when it lands.
        assert_eq!(read_at("writing"), None, "{table}");
    }

    cleanup_db(&path);
}

#[test]
fn test_child_note_repair_detaches_only_cross_project_parents() {
    let path = temp_db_path("child-note-cross-project");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 38;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the columns the 0039 repair reads and writes.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT NOT NULL);
        INSERT INTO branches (id, project_id) VALUES
            ('moved',  'target'),
            ('stayed', 'source');
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, project_id TEXT NOT NULL);
        INSERT INTO project_notes (id, project_id) VALUES
            ('source-plan', 'source'),
            ('target-plan', 'target');
        CREATE TABLE notes (id TEXT PRIMARY KEY, branch_id TEXT NOT NULL, parent_project_note_id TEXT);
        INSERT INTO notes (id, branch_id, parent_project_note_id) VALUES
            ('moved-child',    'moved',       'source-plan'),
            ('stayed-child',   'stayed',      'source-plan'),
            ('target-child',   'moved',       'target-plan'),
            ('dangling-child', 'moved',       'deleted-plan'),
            ('orphan-child',   'gone-branch', 'source-plan'),
            ('plain',          'moved',       NULL);
        -- The table 0040 adds its columns to.
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_projects_table(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);

    let parent_of = |id: &str| -> Option<String> {
        conn.query_row(
            "SELECT parent_project_note_id FROM notes WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };
    // A branch moved before moves cleared the link: its child is cut loose
    // from the project note it left behind.
    assert_eq!(parent_of("moved-child"), None);
    // Same-project links are what child notes are meant to have.
    assert_eq!(parent_of("stayed-child").as_deref(), Some("source-plan"));
    assert_eq!(parent_of("target-child").as_deref(), Some("target-plan"));
    // With its parent or its branch gone there is no project to compare, so
    // the link stays put.
    assert_eq!(parent_of("dangling-child").as_deref(), Some("deleted-plan"));
    assert_eq!(parent_of("orphan-child").as_deref(), Some("source-plan"));
    assert_eq!(parent_of("plain"), None);

    cleanup_db(&path);
}

#[test]
fn test_session_pre_head_and_blox_command_migration_leaves_existing_rows_null() {
    let path = temp_db_path("session-pre-head-blox-command");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 39;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the table 0040 adds its columns to, plus the one 0042 alters
        -- so the run reaches the current version.
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        INSERT INTO sessions (id) VALUES ('old');
        CREATE TABLE branches (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    add_trigger_tables(&conn);
    add_message_image_ids(&conn);
    add_projects_table(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    let (pre_head, command): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT pre_head_sha, blox_command_id FROM sessions WHERE id = 'old'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(pre_head, None);
    assert_eq!(command, None);

    cleanup_db(&path);
}

#[test]
fn test_session_started_by_migration_leaves_existing_rows_null() {
    let path = temp_db_path("session-started-by");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 41;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the table 0042 adds its column to, plus the table 0044 alters.
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        INSERT INTO sessions (id) VALUES ('old');
        CREATE TABLE branches (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    add_message_image_ids(&conn);
    add_projects_table(&conn);
    add_note_tables(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    let started_by: Option<String> = conn
        .query_row(
            "SELECT started_by FROM sessions WHERE id = 'old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        started_by, None,
        "a UI-started row predating 0042 reads NULL"
    );

    cleanup_db(&path);
}

#[test]
fn test_artifact_delete_cleanup_migration_spares_disconnected_sessions() {
    let path = temp_db_path("artifact-delete-spares-disconnected");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 40;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        CREATE TABLE sessions (id TEXT PRIMARY KEY, status TEXT NOT NULL);
        -- The table 0042 alters, so the run reaches the current version.
        CREATE TABLE branches (id TEXT PRIMARY KEY);
        CREATE TABLE commits (id TEXT PRIMARY KEY, session_id TEXT);
        CREATE TABLE notes (id TEXT PRIMARY KEY, session_id TEXT);
        CREATE TABLE reviews (id TEXT PRIMARY KEY, session_id TEXT);
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, session_id TEXT);
        CREATE TABLE images (id TEXT PRIMARY KEY, session_id TEXT);
        -- The 0005 trigger, which spared only running sessions.
        CREATE TRIGGER trg_cleanup_session_after_commit_delete
        AFTER DELETE ON commits
        WHEN OLD.session_id IS NOT NULL
        BEGIN
            DELETE FROM sessions
            WHERE id = OLD.session_id AND status != 'running';
        END;
        INSERT INTO sessions (id, status) VALUES
            ('running', 'running'),
            ('disconnected', 'disconnected'),
            ('completed', 'completed');
        ",
    )
    .unwrap();
    add_message_image_ids(&conn);
    add_projects_table(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    for (table, prefix) in [
        ("commits", "c"),
        ("notes", "n"),
        ("reviews", "r"),
        ("project_notes", "p"),
        ("images", "i"),
    ] {
        for session in ["running", "disconnected", "completed"] {
            conn.execute(
                &format!("INSERT INTO {table} (id, session_id) VALUES (?1, ?2)"),
                params![format!("{prefix}-{session}"), session],
            )
            .unwrap();
        }
    }
    for table in ["commits", "notes", "reviews", "project_notes", "images"] {
        conn.execute(&format!("DELETE FROM {table}"), []).unwrap();
    }
    let mut stmt = conn.prepare("SELECT id FROM sessions ORDER BY id").unwrap();
    let left = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    // A session whose turn may still be running remotely keeps its row once
    // its last artifact goes, like a running one; a finished one is cleaned up.
    assert_eq!(left, vec!["disconnected", "running"]);
    drop(stmt);

    cleanup_db(&path);
}

#[test]
fn test_control_grants_migration_creates_the_table_and_cascades_on_project() {
    let path = temp_db_path("control-grants");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 42;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the table 0043 references, plus the tables 0044, 0045 and 0046
        -- alter.
        CREATE TABLE projects (id TEXT PRIMARY KEY);
        INSERT INTO projects (id) VALUES ('p1');
        CREATE TABLE branches (id TEXT PRIMARY KEY);
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    add_message_image_ids(&conn);
    add_note_tables(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(table_exists(&conn, "control_grants"));
    for column in [
        "id",
        "client",
        "scope_project_id",
        "access",
        "reconnect_secret_hash",
        "created_at",
        "expires_at",
        "last_used_at",
        "revoked_at",
    ] {
        assert!(
            column_exists(&conn, "control_grants", column),
            "missing column {column}"
        );
    }
    conn.execute(
        "INSERT INTO control_grants (id, client, scope_project_id, access,          reconnect_secret_hash, created_at, expires_at)          VALUES ('g1', 'agent', 'p1', 'write', 'h1', 1, 2)",
        [],
    )
    .unwrap();
    assert!(
        conn.execute(
            "INSERT INTO control_grants (id, client, scope_project_id, access,              reconnect_secret_hash, created_at, expires_at)              VALUES ('g2', 'agent', NULL, 'admin', 'h2', 1, 2)",
            [],
        )
        .is_err(),
        "access is CHECKed to read/write"
    );
    conn.execute("DELETE FROM projects WHERE id = 'p1'", [])
        .unwrap();
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM control_grants", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 0, "a project-scoped grant goes with its project");

    cleanup_db(&path);
}

/// 0044 adds the deferred-push columns to `branches`; existing rows read as
/// not armed, and a fresh store round-trips the flag.
#[test]
fn test_branch_deferred_push_migration_leaves_existing_branches_unarmed() {
    let path = temp_db_path("branch-deferred-push");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 43;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the table 0044 adds its columns to, plus the table 0045 and
        -- 0046 alter.
        CREATE TABLE branches (id TEXT PRIMARY KEY, project_id TEXT);
        INSERT INTO branches (id, project_id) VALUES ('a', 'p'), ('b', 'p');
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        ",
    )
    .unwrap();
    add_message_image_ids(&conn);
    add_projects_table(&conn);
    add_note_tables(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "branches", "deferred_push"));
    assert!(column_exists(
        &conn,
        "branches",
        "deferred_push_requested_at"
    ));

    let unarmed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM branches
             WHERE deferred_push IS NULL AND deferred_push_requested_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unarmed, 2);
    drop(conn);

    cleanup_db(&path);
}

#[test]
fn test_fresh_store_has_the_deferred_push_columns() {
    let path = temp_db_path("fresh-deferred-push");
    let store = Store::new(&path).unwrap();
    let project = super::Project::new("owner/repo");
    store.create_project(&project).unwrap();
    let branch = super::Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let armed = super::DeferredPush {
        force: true,
        no_verify: false,
        requested_at: 42,
    };
    store
        .set_branch_deferred_push(&branch.id, Some(armed))
        .unwrap();
    assert_eq!(
        store.get_branch(&branch.id).unwrap().unwrap().deferred_push,
        Some(armed)
    );
    drop(store);

    cleanup_db(&path);
}

#[test]
fn test_project_tags_migration_then_import_moves_status_overrides_into_tags() {
    let path = temp_db_path("project-tags-import");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 44;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- 0047 and 0048 only alter `sessions`.
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        -- The projects table as of 0032 (baseline + status_override). 0044 only
        -- alters `branches`, so start past it.
        CREATE TABLE projects (
            id              TEXT PRIMARY KEY,
            name            TEXT NOT NULL,
            github_repo     TEXT,
            location        TEXT NOT NULL DEFAULT 'local',
            subpath         TEXT,
            created_at      INTEGER NOT NULL,
            updated_at      INTEGER NOT NULL,
            status_override TEXT
        );
        CREATE UNIQUE INDEX idx_projects_name ON projects(name);
        INSERT INTO projects (id, name, created_at, updated_at, status_override) VALUES
            ('p-custom', 'custom', 1, 1, 'c0ffee00-0000-4000-8000-000000000001'),
            ('p-builtin', 'builtin', 2, 2, 'done'),
            ('p-dangling', 'dangling', 3, 3, 'deleted-option'),
            ('p-default', 'default', 4, 4, NULL);
        ",
    )
    .unwrap();
    add_message_image_ids(&conn);
    add_note_tables(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    let prefs = serde_json::json!({
        "theme": "dark",
        "project-status-options": [
            { "id": "done", "label": "Done", "icon": "circle-check", "color": "green" },
            {
                "id": "c0ffee00-0000-4000-8000-000000000001",
                "label": "Waiting on design",
                "icon": "palette",
                "color": "purple"
            }
        ]
    });
    let options = super::parse_legacy_status_options(Some(&prefs));
    assert_eq!(
        store.import_legacy_project_statuses(&options).unwrap(),
        super::LegacyImportOutcome::Imported {
            tags: 2,
            assignments: 2,
            dropped_dangling: 1,
        }
    );
    // A later launch finds the marker gone.
    assert_eq!(
        store.import_legacy_project_statuses(&options).unwrap(),
        super::LegacyImportOutcome::AlreadyImported
    );
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(!table_exists(&conn, "legacy_project_status_import"));

    let group: (String, String, i64, i64) = conn
        .query_row(
            "SELECT id, name, position, is_icon_group FROM tag_groups",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(group, ("status".into(), "Status".into(), 0, 1));

    let mut stmt = conn
        .prepare("SELECT id, name, color, icon, position FROM tags ORDER BY position")
        .unwrap();
    let tags = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        tags,
        vec![
            (
                "done".to_string(),
                "Done".to_string(),
                "green".to_string(),
                "circle-check".to_string(),
                0
            ),
            (
                "c0ffee00-0000-4000-8000-000000000001".to_string(),
                "Waiting on design".to_string(),
                "purple".to_string(),
                "palette".to_string(),
                1
            ),
        ]
    );
    drop(stmt);

    let mut stmt = conn
        .prepare("SELECT project_id, tag_id, sort_order FROM project_tags ORDER BY project_id")
        .unwrap();
    let assignments = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        assignments,
        vec![
            ("p-builtin".to_string(), "done".to_string(), None),
            (
                "p-custom".to_string(),
                "c0ffee00-0000-4000-8000-000000000001".to_string(),
                None
            ),
        ]
    );
    drop(stmt);

    // The old column is frozen, not cleared: it stays a recovery source.
    let mut stmt = conn
        .prepare("SELECT id, status_override FROM projects ORDER BY id")
        .unwrap();
    let overrides = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        overrides,
        vec![
            ("p-builtin".to_string(), Some("done".to_string())),
            (
                "p-custom".to_string(),
                Some("c0ffee00-0000-4000-8000-000000000001".to_string())
            ),
            ("p-dangling".to_string(), Some("deleted-option".to_string())),
            ("p-default".to_string(), None),
        ]
    );
    drop(stmt);

    cleanup_db(&path);
}

#[test]
fn test_tag_group_sidebar_migration_adds_the_column_off_for_existing_groups() {
    let path = temp_db_path("tag-group-sidebar");
    let conn = Connection::open(&path).unwrap();
    // The tag tables as of 0045, with a group already in them.
    conn.execute_batch(
        "
        PRAGMA user_version = 45;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- 0047 and 0048 only alter `sessions`.
        CREATE TABLE sessions (id TEXT PRIMARY KEY);
        CREATE TABLE projects (
            id              TEXT PRIMARY KEY,
            name            TEXT NOT NULL,
            github_repo     TEXT,
            location        TEXT NOT NULL DEFAULT 'local',
            subpath         TEXT,
            created_at      INTEGER NOT NULL,
            updated_at      INTEGER NOT NULL,
            status_override TEXT
        );
        CREATE TABLE tag_groups (
            id            TEXT PRIMARY KEY,
            name          TEXT NOT NULL,
            position      INTEGER NOT NULL,
            is_icon_group INTEGER NOT NULL DEFAULT 0 CHECK (is_icon_group IN (0, 1)),
            created_at    INTEGER NOT NULL,
            updated_at    INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX idx_tag_groups_name ON tag_groups (name COLLATE NOCASE);
        CREATE UNIQUE INDEX idx_tag_groups_icon ON tag_groups (is_icon_group) WHERE is_icon_group = 1;
        CREATE TABLE tags (
            id         TEXT PRIMARY KEY,
            group_id   TEXT REFERENCES tag_groups (id),
            name       TEXT NOT NULL,
            color      TEXT NOT NULL CHECK (color IN ('green','red','amber','blue','purple','cyan','gray')),
            icon       TEXT,
            position   INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX idx_tags_scope_name ON tags (ifnull(group_id, ''), name COLLATE NOCASE);
        CREATE INDEX idx_tags_group ON tags (group_id, position);
        CREATE TABLE project_tags (
            project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            tag_id     TEXT NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
            sort_order INTEGER,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (project_id, tag_id)
        );
        CREATE INDEX idx_project_tags_tag ON project_tags (tag_id);
        INSERT INTO tag_groups (id, name, position, is_icon_group, created_at, updated_at)
            VALUES ('status', 'Status', 0, 1, 1, 1);
        ",
    )
    .unwrap();
    add_message_image_ids(&conn);
    add_note_tables(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    let state = store.get_tag_state().unwrap();
    assert_eq!(state.groups.len(), 1);
    // An existing group's board starts unpinned, and the icon flag is kept.
    assert!(!state.groups[0].show_in_sidebar);
    assert!(state.groups[0].is_icon_group);
    store.set_tag_group_sidebar("status", true).unwrap();
    assert!(store.get_tag_state().unwrap().groups[0].show_in_sidebar);
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "tag_groups", "show_in_sidebar"));
    let shown: i64 = conn
        .query_row(
            "SELECT show_in_sidebar FROM tag_groups WHERE id = 'status'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(shown, 1);
    // The CHECK admits only 0 and 1.
    assert!(conn
        .execute("UPDATE tag_groups SET show_in_sidebar = 2", [])
        .is_err());

    cleanup_db(&path);
}

#[test]
fn test_message_image_ids_index_migration_indexes_existing_attachments() {
    let path = temp_db_path("message-image-ids-index");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 48;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the two tables the chat reference check reads, with the
        -- baseline columns of `session_messages` and the one queued column it
        -- searches.
        CREATE TABLE session_messages (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id  TEXT NOT NULL,
            role        TEXT NOT NULL,
            content     TEXT NOT NULL,
            created_at  INTEGER NOT NULL,
            image_ids   TEXT DEFAULT NULL
        );
        CREATE TABLE queued_session_messages (id TEXT PRIMARY KEY, image_ids TEXT);
        -- The batched check reads the note bodies in the same pass.
        CREATE TABLE notes (id TEXT PRIMARY KEY, content TEXT NOT NULL);
        CREATE TABLE project_notes (id TEXT PRIMARY KEY, content TEXT NOT NULL);
        INSERT INTO session_messages (session_id, role, content, created_at, image_ids) VALUES
            ('s', 'user', 'no attachments', 1, NULL),
            ('s', 'user', 'two attachments', 2, '[\"img-sent-1\",\"img-sent-2\"]'),
            ('s', 'assistant', 'a reply', 3, NULL);
        INSERT INTO queued_session_messages (id, image_ids) VALUES
            ('q-1', NULL),
            ('q-2', '[\"img-queued\"]');
        ",
    )
    .unwrap();
    add_projects_table(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    // The messages written before the upgrade answer the check afterwards.
    let store = Store::new(&path).unwrap();
    assert!(store.image_has_chat_references("img-sent-1").unwrap());
    assert!(store.image_has_chat_references("img-sent-2").unwrap());
    assert!(store.image_has_chat_references("img-queued").unwrap());
    assert!(!store.image_has_chat_references("img-sent").unwrap());
    assert!(!store.image_has_chat_references("img-unused").unwrap());
    // And the batched pass, which is what the app runs, answers the same.
    let ids = [
        "img-sent-1",
        "img-sent-2",
        "img-queued",
        "img-sent",
        "img-unused",
    ];
    let references = store.media_references(ids, None).unwrap();
    for id in ids {
        assert_eq!(
            references.in_chat(id),
            store.image_has_chat_references(id).unwrap(),
            "{id}"
        );
    }
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(index_exists(&conn, "idx_session_messages_image_ids"));

    // Partial: messages without attachments stay out of the index.
    let index_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type = 'index' AND name = 'idx_session_messages_image_ids'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        index_sql.contains("WHERE image_ids IS NOT NULL"),
        "expected a partial index, got: {index_sql}"
    );
    let indexed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session_messages INDEXED BY idx_session_messages_image_ids
             WHERE image_ids IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexed, 1);
    let messages: i64 = conn
        .query_row("SELECT COUNT(*) FROM session_messages", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(messages, 3);

    super::images_tests::assert_chat_reference_check_reads_the_index(&conn);
    drop(conn);

    cleanup_db(&path);
}

#[test]
fn test_project_created_by_migration_leaves_existing_projects_without_a_creator() {
    let path = temp_db_path("project-created-by");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 49;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the table 0050 adds its column to, with its baseline columns.
        CREATE TABLE projects (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            github_repo TEXT,
            location    TEXT NOT NULL DEFAULT 'local',
            subpath     TEXT,
            created_at  INTEGER NOT NULL,
            updated_at  INTEGER NOT NULL
        );
        INSERT INTO projects (id, name, created_at, updated_at) VALUES ('old', 'Old', 1, 1);
        ",
    )
    .unwrap();
    add_note_tables(&conn);
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    // A project that predates the column has no creator, so no control
    // actor reaches it through one.
    let old = store.get_project("old").unwrap().unwrap();
    assert_eq!(old.name, "Old");
    assert_eq!(old.created_by, None);
    // A project created after the upgrade keeps the creator it was given.
    let made = super::Project::named("Made").with_created_by("session:s1");
    store.create_project(&made).unwrap();
    assert_eq!(
        store.get_project(&made.id).unwrap().unwrap().created_by,
        Some("session:s1".to_string())
    );
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(column_exists(&conn, "projects", "created_by"));
    let stored: Vec<(String, Option<String>)> = conn
        .prepare("SELECT id, created_by FROM projects ORDER BY created_at")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        stored,
        vec![
            ("old".to_string(), None),
            (made.id, Some("session:s1".to_string())),
        ]
    );
    drop(conn);

    cleanup_db(&path);
}

#[test]
fn test_note_versions_migration_starts_existing_notes_with_no_versions() {
    let path = temp_db_path("note-versions");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 50;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- The two tables 0051 hangs its triggers on, with the columns the
        -- store reads and writes for a note. No foreign keys: nothing here
        -- needs the tables they point at.
        CREATE TABLE notes (
            id                         TEXT PRIMARY KEY,
            branch_id                  TEXT NOT NULL,
            session_id                 TEXT,
            title                      TEXT NOT NULL,
            content                    TEXT NOT NULL,
            created_at                 INTEGER NOT NULL,
            updated_at                 INTEGER NOT NULL,
            completed_at               INTEGER,
            suggested_next_commit_step TEXT,
            suggested_next_note_step   TEXT,
            parent_project_note_id     TEXT,
            subtype                    TEXT,
            read_at                    INTEGER
        );
        CREATE TABLE project_notes (
            id                         TEXT PRIMARY KEY,
            project_id                 TEXT NOT NULL,
            session_id                 TEXT,
            title                      TEXT NOT NULL,
            content                    TEXT NOT NULL,
            created_at                 INTEGER NOT NULL,
            updated_at                 INTEGER NOT NULL,
            completed_at               INTEGER,
            suggested_next_commit_step TEXT,
            suggested_next_note_step   TEXT,
            read_at                    INTEGER
        );
        INSERT INTO notes (id, branch_id, title, content, created_at, updated_at, completed_at) VALUES
            ('old-note', 'b', 'Plan', 'body before the upgrade', 100, 200, 200),
            ('old-untouched', 'b', 'Other', 'never revised', 100, 300, 300);
        INSERT INTO project_notes (id, project_id, title, content, created_at, updated_at, completed_at) VALUES
            ('old-project-note', 'p', 'Research', 'findings before the upgrade', 100, 400, 400);
        ",
    )
    .unwrap();
    add_session_status_columns(&conn);
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    // Nothing is backfilled: a note that predates the table has no previous
    // version, and its text is untouched.
    for id in ["old-note", "old-untouched", "old-project-note"] {
        assert_eq!(store.get_previous_note_version(id).unwrap(), None, "{id}");
    }
    assert_eq!(
        store.get_note("old-note").unwrap().unwrap().content,
        "body before the upgrade"
    );
    // Its history starts at its next revision, with the pre-upgrade text and
    // the time that text was written.
    store
        .update_note_title_and_content("old-note", "Plan", "body after the upgrade", None, None)
        .unwrap();
    let previous = store
        .get_previous_note_version("old-note")
        .unwrap()
        .expect("the first revision after the upgrade keeps a version");
    assert_eq!(previous.title, "Plan");
    assert_eq!(previous.content, "body before the upgrade");
    assert_eq!(previous.saved_at, 200);
    store
        .update_project_note_title_and_content(
            "old-project-note",
            "Research",
            "findings after the upgrade",
            None,
            None,
        )
        .unwrap();
    let previous = store
        .get_previous_note_version("old-project-note")
        .unwrap()
        .expect("project notes keep versions too");
    assert_eq!(previous.content, "findings before the upgrade");
    assert_eq!(previous.saved_at, 400);
    assert_eq!(
        store.get_previous_note_version("old-untouched").unwrap(),
        None
    );
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(table_exists(&conn, "note_versions"));
    assert!(index_exists(&conn, "idx_note_versions_note"));
    for column in ["id", "note_id", "title", "content", "saved_at"] {
        assert!(column_exists(&conn, "note_versions", column), "{column}");
    }
    let count = |conn: &Connection| -> i64 {
        conn.query_row("SELECT COUNT(*) FROM note_versions", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(count(&conn), 2);

    // The triggers stand in for the foreign key the table cannot have: each
    // note table's delete takes that note's versions, and only those.
    conn.execute("DELETE FROM notes WHERE id = 'old-note'", [])
        .unwrap();
    let remaining: Vec<String> = conn
        .prepare("SELECT note_id FROM note_versions")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(remaining, ["old-project-note"]);
    conn.execute(
        "DELETE FROM project_notes WHERE id = 'old-project-note'",
        [],
    )
    .unwrap();
    assert_eq!(count(&conn), 0);
    drop(conn);

    cleanup_db(&path);
}

/// A store from the build before 0052 has every table 0052 touches and no
/// status index. Opening it builds the index over the sessions already there,
/// and the status reads then find those sessions through it.
#[test]
fn test_session_status_index_migration_indexes_existing_sessions() {
    use super::models::{CompletionReason, Session, SessionStatus};

    let path = temp_db_path("session-status-index");
    let store = Store::new(&path).unwrap();
    let running = Session::new_running("still going", std::path::Path::new("/tmp"));
    store.create_session(&running).unwrap();
    let detached = Session::new_running("lost remote turn", std::path::Path::new("/tmp"));
    store.create_session(&detached).unwrap();
    store
        .transition_from_running(
            &detached.id,
            SessionStatus::Error,
            Some("detached"),
            Some(&CompletionReason::Detached),
        )
        .unwrap();
    drop(store);

    // Put the file back to what the previous build left: schema 51, no index.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TRIGGER trg_stamp_session_finished_at;
         DROP INDEX idx_sessions_finished;
         ALTER TABLE sessions DROP COLUMN finished_at;
         DROP INDEX idx_sessions_status;
         DROP TABLE tool_images;
         DROP TABLE session_wakeups;
         ALTER TABLE app_metadata DROP COLUMN tool_image_backfill_cursor;
         DROP INDEX idx_notes_session;
         DROP INDEX idx_project_notes_session;
         ALTER TABLE sessions DROP COLUMN independent_phase;
         ALTER TABLE sessions DROP COLUMN independent_base_sha;
         DROP INDEX idx_notes_search;
         DROP INDEX idx_project_notes_search;
         DROP INDEX idx_reviews_search;
         DROP INDEX idx_commits_session;
         DROP INDEX idx_reviews_session;
         ALTER TABLE branches DROP COLUMN head_repo;
         PRAGMA user_version = 51;",
    )
    .unwrap();
    assert!(!index_exists(&conn, "idx_sessions_status"));
    drop(conn);

    let store = Store::new(&path).unwrap();
    let ids = |sessions: Vec<Session>| -> Vec<String> {
        sessions.into_iter().map(|session| session.id).collect()
    };
    assert_eq!(
        ids(store.get_running_sessions().unwrap()),
        [running.id.clone()]
    );
    assert_eq!(
        ids(store.get_detached_sessions().unwrap()),
        [detached.id.clone()]
    );
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(index_exists(&conn, "idx_sessions_status"));
    super::session_status_sql_tests::assert_status_reads_use_the_index(&conn);
    let indexed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions INDEXED BY idx_sessions_status
             WHERE status IN ('running', 'error')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexed, 2);
    drop(conn);

    cleanup_db(&path);
}

#[test]
fn test_session_wakeups_migration_adds_the_table_and_its_constraints() {
    let path = temp_db_path("session-wakeups");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 54;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL,
            tool_image_backfill_cursor INTEGER NOT NULL DEFAULT 0
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- The table 0055 points its foreign key at, down to the one column
        -- the key needs.
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY
        );
        INSERT INTO sessions (id) VALUES ('waiting'), ('other');
        ",
    )
    .unwrap();
    // 0056 indexes the two note tables, which this minimal schema lacks.
    add_note_session_columns(&conn);
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    // A bare connection does not enforce foreign keys; the store's write
    // connection does (`migrations::open_write_connection`), and the cascade
    // below is the behaviour the table relies on there.
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(table_exists(&conn, "session_wakeups"));
    for column in ["session_id", "mode", "targets", "check_in_at", "created_at"] {
        assert!(column_exists(&conn, "session_wakeups", column), "{column}");
    }
    // Nothing is armed by the upgrade.
    let count = |conn: &Connection| -> i64 {
        conn.query_row("SELECT COUNT(*) FROM session_wakeups", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(count(&conn), 0);

    let insert = |session_id: &str, mode: &str| {
        conn.execute(
            "INSERT INTO session_wakeups (session_id, mode, targets, check_in_at, created_at)
             VALUES (?1, ?2, '[]', NULL, 100)",
            params![session_id, mode],
        )
    };
    insert("waiting", "all").unwrap();
    insert("other", "any").unwrap();
    // One wake-up per session, for a session that exists, in a mode the
    // service knows.
    assert!(insert("waiting", "any").is_err());
    assert!(insert("nobody", "all").is_err());
    conn.execute("DELETE FROM session_wakeups WHERE session_id = 'other'", [])
        .unwrap();
    assert!(insert("other", "most").is_err());
    assert_eq!(count(&conn), 1);

    // The wake-up goes with its session.
    conn.execute("DELETE FROM sessions WHERE id = 'waiting'", [])
        .unwrap();
    assert_eq!(count(&conn), 0);
    drop(conn);

    cleanup_db(&path);
}

/// A store from the build before 0053 has settled tool rows with their
/// images as base64 in the row. Opening it adds the empty table and moves
/// nothing: the rows are as they were, no file is written, and the images
/// read as before.
#[test]
fn test_tool_images_migration_leaves_existing_rows_inline() {
    use super::models::{AcpMessageMetadata, MessageRole, Session};
    use super::ToolImageField;
    use base64::Engine;

    let path = temp_db_path("tool-images");
    let images = super::tool_image_files::dir_path(&path);
    let png: &[u8] = b"\x89PNG\r\n\x1a\nfrom the old build";
    let raw_output = serde_json::json!([{"type": "image", "source": {
        "type": "base64", "media_type": "image/png",
        "data": base64::engine::general_purpose::STANDARD.encode(png),
    }}]);

    let store = Store::new(&path).unwrap();
    let session = Session::new_running("screenshots", std::path::Path::new("/tmp"));
    store.create_session(&session).unwrap();
    let id = store
        .add_session_message(&session.id, MessageRole::ToolCall, "Read shot.png")
        .unwrap();
    drop(store);

    // Put the file back to what the previous build left: schema 52, no
    // table, and the row settled with its image inline.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TRIGGER trg_stamp_session_finished_at;
         DROP INDEX idx_sessions_finished;
         ALTER TABLE sessions DROP COLUMN finished_at;
         DROP TABLE tool_images;
         DROP TABLE session_wakeups;
         ALTER TABLE app_metadata DROP COLUMN tool_image_backfill_cursor;
         DROP INDEX idx_notes_session;
         DROP INDEX idx_project_notes_session;
         ALTER TABLE sessions DROP COLUMN independent_phase;
         ALTER TABLE sessions DROP COLUMN independent_base_sha;
         DROP INDEX idx_notes_search;
         DROP INDEX idx_project_notes_search;
         DROP INDEX idx_reviews_search;
         DROP INDEX idx_commits_session;
         DROP INDEX idx_reviews_session;
         ALTER TABLE branches DROP COLUMN head_repo;
         PRAGMA user_version = 52;",
    )
    .unwrap();
    conn.execute(
        "UPDATE session_messages
         SET acp_event_kind = 'tool_call', acp_tool_status = 'completed', acp_raw_output = ?1
         WHERE id = ?2",
        params![raw_output.to_string(), id],
    )
    .unwrap();
    drop(conn);

    let store = Store::new(&path).unwrap();
    let image = store
        .get_tool_image(id, ToolImageField::Output, 0)
        .unwrap()
        .unwrap();
    assert_eq!(
        (image.mime_type.as_str(), image.bytes.as_slice()),
        ("image/png", png)
    );
    assert_eq!(
        store.get_session_messages(&session.id).unwrap()[0]
            .acp
            .acp_raw_output,
        Some(serde_json::json!([
            {"type": "image", "ref": format!("{id}/output/0"), "mimeType": "image/png"}
        ]))
    );
    // A later write to the settled row that brings no body leaves it alone.
    store
        .update_message_acp_metadata(
            id,
            &AcpMessageMetadata {
                acp_tool_status: Some("completed".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        store.get_session_replay_messages(&session.id).unwrap()[0]
            .acp
            .acp_raw_output,
        Some(raw_output)
    );
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM tool_images", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0);
    assert!(!images.exists(), "no file is written for an existing row");
    // 0054: the walk that moves such rows has not started.
    let cursor: i64 = conn
        .query_row(
            "SELECT tool_image_backfill_cursor FROM app_metadata WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cursor, 0);
    drop(conn);

    // The walk the app runs after launch moves the row, and it reads the
    // same.
    let store = Store::new(&path).unwrap();
    let moved = store.backfill_tool_images().unwrap().expect("a walk");
    assert!(moved.finished);
    assert_eq!((moved.rows, moved.images), (1, 1));
    let image = store
        .get_tool_image(id, ToolImageField::Output, 0)
        .unwrap()
        .unwrap();
    assert_eq!(
        (image.mime_type.as_str(), image.bytes.as_slice()),
        ("image/png", png)
    );
    assert!(images.exists());
    drop(store);

    cleanup_db(&path);
}

/// A store from the build before 0056 has notes and project notes and no
/// index on their sessions. Opening it builds both indexes over the rows
/// already there: each note is found by its session through them, notes no
/// session wrote included in neither search, and deleting a session's last
/// note still deletes the session.
#[test]
fn test_note_session_index_migration_indexes_existing_notes() {
    use super::models::{Branch, Note, Project, ProjectNote, Session, SessionStatus};

    let path = temp_db_path("note-session-index");
    let store = Store::new(&path).unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let finished_session = || {
        let session = Session::new_running("write a note", std::path::Path::new("/tmp"));
        store.create_session(&session).unwrap();
        store
            .update_session_status(&session.id, SessionStatus::Completed, None, None)
            .unwrap();
        session
    };
    let note_session = finished_session();
    let note = Note::new(&branch.id, "research", "body").with_session(&note_session.id);
    store.create_note(&note).unwrap();
    let project_note_session = finished_session();
    let project_note =
        ProjectNote::new(&project.id, "overview", "body").with_session(&project_note_session.id);
    store.create_project_note(&project_note).unwrap();
    store
        .create_note(&Note::new_standalone(&branch.id, "written", "body"))
        .unwrap();
    drop(store);

    // Put the file back to what the previous build left: schema 55, no
    // session index on either table.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TRIGGER trg_stamp_session_finished_at;
         DROP INDEX idx_sessions_finished;
         ALTER TABLE sessions DROP COLUMN finished_at;
         DROP INDEX idx_notes_session;
         DROP INDEX idx_project_notes_session;
         ALTER TABLE sessions DROP COLUMN independent_phase;
         ALTER TABLE sessions DROP COLUMN independent_base_sha;
         DROP INDEX idx_notes_search;
         DROP INDEX idx_project_notes_search;
         DROP INDEX idx_reviews_search;
         DROP INDEX idx_commits_session;
         DROP INDEX idx_reviews_session;
         ALTER TABLE branches DROP COLUMN head_repo;
         PRAGMA user_version = 55;",
    )
    .unwrap();
    assert!(!index_exists(&conn, "idx_notes_session"));
    assert!(!index_exists(&conn, "idx_project_notes_session"));
    drop(conn);

    let store = Store::new(&path).unwrap();
    assert_eq!(
        store
            .get_note_by_session(&note_session.id)
            .unwrap()
            .map(|found| found.id),
        Some(note.id.clone())
    );
    assert_eq!(
        store
            .get_project_note_by_session(&project_note_session.id)
            .unwrap()
            .map(|found| found.id),
        Some(project_note.id.clone())
    );
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(index_exists(&conn, "idx_notes_session"));
    assert!(index_exists(&conn, "idx_project_notes_session"));
    super::note_session_index_tests::assert_note_session_reads_use_the_index(&conn);
    let indexed = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
    // One entry per row, the note no session wrote under NULL.
    assert_eq!(
        indexed(
            "SELECT COUNT(*) FROM notes INDEXED BY idx_notes_session WHERE session_id IS NOT NULL"
        ),
        1
    );
    assert_eq!(
        indexed("SELECT COUNT(*) FROM notes INDEXED BY idx_notes_session WHERE session_id IS NULL"),
        1
    );
    assert_eq!(
        indexed(
            "SELECT COUNT(*) FROM project_notes INDEXED BY idx_project_notes_session
             WHERE session_id IS NOT NULL"
        ),
        1
    );
    drop(conn);

    let store = Store::new(&path).unwrap();
    store.delete_note(&note.id).unwrap();
    assert!(store.get_session(&note_session.id).unwrap().is_none());
    assert!(store
        .get_session(&project_note_session.id)
        .unwrap()
        .is_some());
    drop(store);

    cleanup_db(&path);
}

/// A store from the build before 0057 has sessions with no phase. Opening it
/// adds the two columns and marks nothing.
#[test]
fn test_session_independent_phase_migration_leaves_existing_sessions_serial() {
    let path = temp_db_path("session-independent-phase");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "
        PRAGMA user_version = 56;
        CREATE TABLE app_metadata (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            app_version TEXT NOT NULL
        );
        INSERT INTO app_metadata (id, app_version) VALUES (1, '0.2.9');
        -- Only the table 0057 adds its columns to.
        CREATE TABLE sessions (id TEXT PRIMARY KEY, status TEXT NOT NULL);
        INSERT INTO sessions (id, status) VALUES ('queued', 'queued');
        INSERT INTO sessions (id, status) VALUES ('running', 'running');
        INSERT INTO sessions (id, status) VALUES ('done', 'completed');
        ",
    )
    .unwrap();
    // 0058 indexes the note and review tables, and 0059 the commit and
    // review tables, which this minimal schema lacks.
    add_search_index_columns(&conn);
    add_artifact_session_columns(&conn);
    add_session_finish_columns(&conn);
    add_branch_head_repo_source(&conn);
    drop(conn);

    let store = Store::new(&path).unwrap();
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    // No phase is what marks a serial session, so every row that predates
    // the column keeps the scheduling it had, whatever its status.
    let marked: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions
             WHERE independent_phase IS NOT NULL OR independent_base_sha IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(marked, 0);
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 3);

    cleanup_db(&path);
}

/// A store from the build before 0058 has notes, project notes and reviews
/// and no search index on any of them. Opening it builds the three indexes
/// over the rows already there: project search lists every titled row from
/// them, with the title and `updated_at` the tables hold, and the untitled
/// rows have no entry.
#[test]
fn test_project_search_index_migration_indexes_existing_titles() {
    use super::models::{Branch, Note, Project, ProjectNote, Review, ReviewScope};

    let path = temp_db_path("project-search-index");
    let store = Store::new(&path).unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    // A body long enough to sit in overflow pages, ahead of `updated_at`.
    let note = Note::new(&branch.id, "research", &"findings ".repeat(4_000));
    store.create_note(&note).unwrap();
    let project_note = ProjectNote::new(&project.id, "overview", "body");
    store.create_project_note(&project_note).unwrap();
    let stub = ProjectNote::new(&project.id, "", "");
    store.create_project_note(&stub).unwrap();
    let review = Review::new(&branch.id, "abc123", ReviewScope::Commit);
    store.create_review(&review).unwrap();
    store.update_review_title(&review.id, "login flow").unwrap();
    let untitled = Review::new(&branch.id, "def456", ReviewScope::Commit);
    store.create_review(&untitled).unwrap();
    let review_updated_at: i64 = {
        let conn = store.conn.lock().unwrap();
        conn.query_row(
            "SELECT updated_at FROM reviews WHERE id = ?1",
            params![review.id],
            |row| row.get(0),
        )
        .unwrap()
    };
    drop(store);

    // Put the file back to what the previous build left: schema 57, no
    // search index on any of the three tables.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TRIGGER trg_stamp_session_finished_at;
         DROP INDEX idx_sessions_finished;
         ALTER TABLE sessions DROP COLUMN finished_at;
         DROP INDEX idx_notes_search;
         DROP INDEX idx_project_notes_search;
         DROP INDEX idx_reviews_search;
         DROP INDEX idx_commits_session;
         DROP INDEX idx_reviews_session;
         ALTER TABLE branches DROP COLUMN head_repo;
         PRAGMA user_version = 57;",
    )
    .unwrap();
    for index in [
        "idx_notes_search",
        "idx_project_notes_search",
        "idx_reviews_search",
    ] {
        assert!(!index_exists(&conn, index), "{index}");
    }
    drop(conn);

    let store = Store::new(&path).unwrap();
    let mut items: Vec<(String, String, i64)> = store
        .list_project_search_items()
        .unwrap()
        .into_iter()
        .map(|item| (item.id, item.title, item.updated_at))
        .collect();
    items.sort();
    let mut expected = vec![
        (note.id.clone(), "research".to_string(), note.updated_at),
        (
            project_note.id.clone(),
            "overview".to_string(),
            project_note.updated_at,
        ),
        (
            review.id.clone(),
            "login flow".to_string(),
            review_updated_at,
        ),
    ];
    expected.sort();
    assert_eq!(items, expected);
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    super::project_search_index_tests::assert_project_search_reads_use_the_covering_indexes(&conn);
    // One entry per titled row, none for the stub or the untitled review.
    for (table, index, entries) in [
        ("notes", "idx_notes_search", 1),
        ("project_notes", "idx_project_notes_search", 1),
        ("reviews", "idx_reviews_search", 1),
    ] {
        assert!(index_exists(&conn, index), "{index}");
        let indexed: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM {table} INDEXED BY {index}
                     WHERE title IS NOT NULL AND title <> ''"
                ),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexed, entries, "{index}");
    }
    // The untitled rows are still in their tables.
    let rows = |table: &str| -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    assert_eq!(rows("project_notes"), 2);
    assert_eq!(rows("reviews"), 2);
    drop(conn);

    cleanup_db(&path);
}

/// A store from the build before 0059 has commits and reviews written by
/// sessions and no index on either's `session_id`. Opening it builds the two
/// indexes over the rows already there: each session's commit and review is
/// found through them, a parent's in-flight children are listed as before,
/// one parent at a time or several at once, and the read builds no index of
/// its own.
#[test]
fn test_commit_and_review_session_index_migration_indexes_existing_rows() {
    use super::models::{Branch, Commit, Project, Review, ReviewScope, Session};
    use std::path::Path;

    let path = temp_db_path("artifact-session-index");
    let store = Store::new(&path).unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let parent = Session::new_running("project session", Path::new("/tmp"));
    store.create_session(&parent).unwrap();
    let other_parent = Session::new_running("another project session", Path::new("/tmp"));
    store.create_session(&other_parent).unwrap();
    let child = |parent: &Session, prompt: &str| {
        let session = Session::new_queued(prompt).with_parent_session(&parent.id);
        store.create_session(&session).unwrap();
        session
    };
    let commit_child = child(&parent, "commit");
    let commit = Commit::new_pending(&branch.id).with_session(&commit_child.id);
    store.create_commit(&commit).unwrap();
    let review_child = child(&parent, "review");
    let review =
        Review::new(&branch.id, "abc123", ReviewScope::Commit).with_session(&review_child.id);
    store.create_review(&review).unwrap();
    let other_child = child(&other_parent, "commit");
    let other_commit = Commit::new_pending(&branch.id).with_session(&other_child.id);
    store.create_commit(&other_commit).unwrap();
    // A commit and a review no session wrote.
    store
        .create_commit(&Commit::new_with_sha(&branch.id, "def456"))
        .unwrap();
    store
        .create_review(&Review::new(&branch.id, "def456", ReviewScope::Commit))
        .unwrap();
    drop(store);

    // Put the file back to what the previous build left: schema 58, no
    // session index on either table.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TRIGGER trg_stamp_session_finished_at;
         DROP INDEX idx_sessions_finished;
         ALTER TABLE sessions DROP COLUMN finished_at;
         DROP INDEX idx_commits_session;
         DROP INDEX idx_reviews_session;
         ALTER TABLE branches DROP COLUMN head_repo;
         PRAGMA user_version = 58;",
    )
    .unwrap();
    for index in ["idx_commits_session", "idx_reviews_session"] {
        assert!(!index_exists(&conn, index), "{index}");
    }
    drop(conn);

    let store = Store::new(&path).unwrap();
    let found = store.get_commit_by_session(&commit_child.id).unwrap();
    assert_eq!(found.map(|found| found.id), Some(commit.id.clone()));
    let found = store.get_review_by_session(&review_child.id).unwrap();
    assert_eq!(found.map(|found| found.id), Some(review.id.clone()));
    let kinds = |children: &[super::ChildSessionInfo]| -> Vec<(String, String)> {
        children
            .iter()
            .map(|child| (child.session_id.clone(), child.session_type.clone()))
            .collect()
    };
    let expected = vec![
        (commit_child.id.clone(), "commit".to_string()),
        (review_child.id.clone(), "review".to_string()),
    ];
    let other_expected = vec![(other_child.id.clone(), "commit".to_string())];
    assert_eq!(
        kinds(&store.list_active_child_sessions(&parent.id).unwrap()),
        expected
    );
    let by_parent = store
        .list_active_child_sessions_by_parent(&[parent.id.clone(), other_parent.id.clone()])
        .unwrap();
    assert_eq!(by_parent.len(), 2);
    assert_eq!(kinds(&by_parent[&parent.id]), expected);
    assert_eq!(kinds(&by_parent[&other_parent.id]), other_expected);
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    super::artifact_session_index_tests::assert_child_session_reads_use_the_session_indexes(&conn);
    super::artifact_session_index_tests::assert_artifact_session_reads_use_the_index(&conn);
    // One entry under a session for each row a session wrote; the rows no
    // session wrote are still in their tables.
    for (table, index, by_session, rows) in [
        ("commits", "idx_commits_session", 2, 3),
        ("reviews", "idx_reviews_session", 1, 2),
    ] {
        assert!(index_exists(&conn, index), "{index}");
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
        let indexed = count(&format!(
            "SELECT COUNT(*) FROM {table} INDEXED BY {index} WHERE session_id IS NOT NULL"
        ));
        assert_eq!(indexed, by_session, "{index}");
        assert_eq!(count(&format!("SELECT COUNT(*) FROM {table}")), rows);
    }
    drop(conn);

    cleanup_db(&path);
}

/// A store from the build before 0060 has sessions with no record of when
/// they finished. Opening it gives the latest finished top-level session of
/// each branch, and the latest finished project session of each project, its
/// `updated_at`, which is as close as the row gets, and leaves the rest
/// unset, so "Last updated" sorts existing projects straight away. From then
/// on the trigger stamps each finish as it happens.
#[test]
fn test_session_finished_at_migration_backfills_the_latest_finish_of_each_branch_and_project() {
    use super::models::{Branch, CompletionReason, Project, ProjectNote, Session, SessionStatus};
    use super::{now_timestamp, SessionWakeup, WakeupArtifactKind, WakeupMode, WakeupTarget};
    use std::collections::BTreeMap;
    use std::path::Path;

    let path = temp_db_path("session-finished-at");
    let store = Store::new(&path).unwrap();
    let project = Project::new("test-owner/test-repo");
    store.create_project(&project).unwrap();
    let planning = Project::new("test-owner/planning");
    store.create_project(&planning).unwrap();
    let idle = Project::new("test-owner/idle");
    store.create_project(&idle).unwrap();
    let branch = Branch::new(&project.id, "feature", "main");
    store.create_branch(&branch).unwrap();
    let second_branch = Branch::new(&project.id, "second", "main");
    store.create_branch(&second_branch).unwrap();
    let idle_branch = Branch::new(&idle.id, "feature", "main");
    store.create_branch(&idle_branch).unwrap();

    let on = |branch: &Branch, prompt: &str| {
        let session = Session::new_running(prompt, Path::new("/tmp")).with_branch(&branch.id);
        store.create_session(&session).unwrap();
        session
    };
    fn end(store: &Store, session: &Session, status: SessionStatus, reason: CompletionReason) {
        assert!(store
            .transition_from_running(&session.id, status, Some("why"), Some(&reason))
            .unwrap());
    }

    let done = on(&branch, "done");
    end(
        &store,
        &done,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );
    let failed = on(&branch, "failed");
    end(
        &store,
        &failed,
        SessionStatus::Error,
        CompletionReason::Crashed,
    );
    let running = on(&branch, "running");
    let second = on(&second_branch, "second");
    end(
        &store,
        &second,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );
    // A project session that ended its turn waiting on the repo session it
    // started, which has since finished.
    let waiting = Session::new_running("waiting", Path::new("/tmp"));
    store.create_session(&waiting).unwrap();
    store
        .create_project_note(&ProjectNote::new(&project.id, "", "").with_session(&waiting.id))
        .unwrap();
    let child = Session::new_running("child", Path::new("/tmp"))
        .with_branch(&branch.id)
        .with_parent_session(&waiting.id);
    store.create_session(&child).unwrap();
    store
        .arm_session_wakeup_unless(
            &SessionWakeup {
                session_id: waiting.id.clone(),
                mode: WakeupMode::All,
                targets: vec![WakeupTarget {
                    session_id: child.id.clone(),
                    artifact_kind: WakeupArtifactKind::Note,
                    artifact_id: "note-1".into(),
                }],
                check_in_at: None,
                created_at: now_timestamp(),
            },
            |_| Ok(false),
        )
        .unwrap();
    end(
        &store,
        &waiting,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );
    end(
        &store,
        &child,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );
    // Two project sessions in another project, both finished.
    let project_session = |prompt: &str| {
        let session = Session::new_running(prompt, Path::new("/tmp"));
        store.create_session(&session).unwrap();
        store
            .create_project_note(&ProjectNote::new(&planning.id, "", "").with_session(&session.id))
            .unwrap();
        end(
            &store,
            &session,
            SessionStatus::Completed,
            CompletionReason::TurnComplete,
        );
        session
    };
    let planned_first = project_session("planned first");
    let planned = project_session("planned");
    // A project whose every session ended some other way.
    let stopped = on(&idle_branch, "stopped");
    end(
        &store,
        &stopped,
        SessionStatus::Cancelled,
        CompletionReason::Interrupted,
    );
    let quit = on(&idle_branch, "quit");
    end(
        &store,
        &quit,
        SessionStatus::Error,
        CompletionReason::AppQuit,
    );
    let detached = on(&idle_branch, "detached");
    end(
        &store,
        &detached,
        SessionStatus::Error,
        CompletionReason::Detached,
    );
    let paused = on(&idle_branch, "paused");
    assert!(store
        .transition_running_to_rate_limited(&paused.id, None, None, None)
        .unwrap());
    drop(store);

    // Put the file back to what the previous build left: schema 59, no
    // finish times, and each row last written at a time of its own.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TRIGGER trg_stamp_session_finished_at;
         DROP INDEX idx_sessions_finished;
         ALTER TABLE sessions DROP COLUMN finished_at;
         ALTER TABLE branches DROP COLUMN head_repo;
         PRAGMA user_version = 59;",
    )
    .unwrap();
    let written_at = [
        (&done, 500),
        (&failed, 700),
        (&running, 800),
        (&second, 400),
        (&waiting, 810),
        (&child, 900),
        (&planned_first, 300),
        (&planned, 600),
        (&stopped, 820),
        (&quit, 830),
        (&detached, 840),
        (&paused, 850),
    ];
    for (session, at) in written_at {
        let rows = conn
            .execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![at, session.id],
            )
            .unwrap();
        assert_eq!(rows, 1);
    }
    drop(conn);

    let store = Store::new(&path).unwrap();
    let activity = |store: &Store| -> BTreeMap<String, i64> {
        store
            .list_project_activity()
            .unwrap()
            .into_iter()
            .map(|row| (row.project_id, row.last_activity_at))
            .collect()
    };
    // The latest top-level finish in each project. The child finished later
    // than either and is left out, and the idle project has no row.
    assert_eq!(
        activity(&store),
        BTreeMap::from([(project.id.clone(), 700), (planning.id.clone(), 600)])
    );

    // A finish after the migration is stamped as it happens.
    let before = now_timestamp();
    end(
        &store,
        &running,
        SessionStatus::Completed,
        CompletionReason::TurnComplete,
    );
    let latest = activity(&store);
    assert!(latest[&project.id] >= before);
    assert_eq!(latest[&planning.id], 600);
    drop(store);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    assert!(index_exists(&conn, "idx_sessions_finished"));
    assert!(trigger_exists(&conn, "trg_stamp_session_finished_at"));
    let finished_at = |session: &Session| -> Option<i64> {
        conn.query_row(
            "SELECT finished_at FROM sessions WHERE id = ?1",
            [&session.id],
            |row| row.get(0),
        )
        .unwrap()
    };
    // The latest finish of each branch and of each project's own sessions,
    // which is all the read can need, a branch that later moves to another
    // project included.
    assert_eq!(finished_at(&failed), Some(700));
    assert_eq!(finished_at(&second), Some(400));
    assert_eq!(finished_at(&planned), Some(600));
    for (name, session) in [
        ("an earlier finish on the branch", &done),
        ("an earlier project session", &planned_first),
        ("child", &child),
        ("waiting", &waiting),
        ("stopped", &stopped),
        ("quit", &quit),
        ("detached", &detached),
        ("paused", &paused),
    ] {
        assert_eq!(finished_at(session), None, "{name}");
    }
    drop(conn);

    cleanup_db(&path);
}

/// A store from the build before 0061 kept a fork pull request's head repo on
/// the repository row. The migration copies it to every branch on the row,
/// which is what the row said about each of them, and leaves branches of
/// other rows, and branches with no row, without one.
#[test]
fn test_branch_head_repo_migration_copies_the_repo_rows_fork_to_its_branches() {
    use super::models::{Branch, Project, ProjectRepo};

    let path = temp_db_path("branch-head-repo");
    let store = Store::new(&path).unwrap();
    let project = Project::new("acme/widgets");
    store.create_project(&project).unwrap();
    let fork_row = ProjectRepo::new(&project.id, "acme/widgets", None).primary();
    let plain_row = ProjectRepo::new(&project.id, "acme/gadgets", None);
    store.create_project_repo(&fork_row, "fix-login").unwrap();
    store.create_project_repo(&plain_row, "feature").unwrap();
    let on = |repo: &ProjectRepo, name: &str| {
        let branch = Branch::new(&project.id, name, "origin/main").with_project_repo(&repo.id);
        store.create_branch(&branch).unwrap();
        branch
    };
    let from_fork = on(&fork_row, "fix-login");
    let fork_sibling = on(&fork_row, "fix-login-2");
    let plain = on(&plain_row, "feature");
    let no_row = Branch::new(&project.id, "legacy", "origin/main");
    store.create_branch(&no_row).unwrap();
    drop(store);

    // Put the file back to what the previous build left: schema 60, the fork
    // on the repository row and no column for it on the branch.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "ALTER TABLE branches DROP COLUMN head_repo;
         PRAGMA user_version = 60;",
    )
    .unwrap();
    conn.execute(
        "UPDATE project_repos SET head_repo = 'forker/widgets' WHERE id = ?1",
        params![fork_row.id],
    )
    .unwrap();
    assert!(!column_exists(&conn, "branches", "head_repo"));
    drop(conn);

    let store = Store::new(&path).unwrap();
    let head_repo = |branch: &Branch| store.get_branch(&branch.id).unwrap().unwrap().head_repo;
    assert_eq!(head_repo(&from_fork).as_deref(), Some("forker/widgets"));
    assert_eq!(head_repo(&fork_sibling).as_deref(), Some("forker/widgets"));
    assert_eq!(head_repo(&plain), None);
    assert_eq!(head_repo(&no_row), None);
    drop(store);

    // The repository row keeps its column and value; nothing reads it now.
    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 61);
    let kept: Option<String> = conn
        .query_row(
            "SELECT head_repo FROM project_repos WHERE id = ?1",
            params![fork_row.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept.as_deref(), Some("forker/widgets"));
    drop(conn);

    cleanup_db(&path);
}

/// A branch written by this build round-trips its fork, and a branch written
/// without one reads back with none.
#[test]
fn test_fresh_store_records_a_branchs_head_repo() {
    let path = temp_db_path("fresh-branch-head-repo");
    let store = Store::new(&path).unwrap();
    let project = super::Project::new("acme/widgets");
    store.create_project(&project).unwrap();
    let from_fork = super::Branch::new(&project.id, "fix-login", "origin/main")
        .with_head_repo(Some("forker/widgets".to_string()));
    let plain = super::Branch::new(&project.id, "feature", "origin/main");
    for branch in [&from_fork, &plain] {
        store.create_branch(branch).unwrap();
    }

    let listed = store.list_branches_for_project(&project.id).unwrap();
    let head_repo = |id: &str| {
        listed
            .iter()
            .find(|branch| branch.id == id)
            .and_then(|branch| branch.head_repo.clone())
    };
    assert_eq!(head_repo(&from_fork.id).as_deref(), Some("forker/widgets"));
    assert_eq!(head_repo(&plain.id), None);
    drop(store);

    cleanup_db(&path);
}
