//! Staged — AI-powered development workspace.
//!
//! Tauri commands for the new frontend, built incrementally.
//! See `src-archive/lib.rs` for the previous implementation.

pub(crate) mod acp_config;
pub mod acp_tools;
pub mod acp_tools_reconciler;
pub mod actions;
pub mod agent;
pub mod app_lifecycle;
mod app_log;
pub mod background_sync;
pub mod blox;
mod branch_teardown;
pub mod branches;
pub(crate) mod commit_reassociation;
pub mod control_server;
pub mod diff_cache;
pub mod diff_commands;
pub mod doctor;
pub mod git;
pub mod github_commands;
pub mod image_commands;
pub mod launch_resume;
pub mod managed_acp_tools;
pub mod managed_node;
pub mod mcp_http_server;
mod mcp_progress;
pub mod migrations;
pub mod note_commands;
mod note_done;
mod note_draft;
mod note_media;
pub mod note_tool;
pub mod note_transfer;
pub mod paths;
#[cfg(feature = "perf-harness")]
mod perf_harness;
pub mod pikchr_mcp;
pub(crate) mod pikchr_subsession;
pub(crate) mod pikchr_validation;
pub(crate) mod pipeline_dependency;
pub mod pr_detection;
pub mod pr_poll_scheduler;
mod preference_events;
pub(crate) mod process_activity;
pub mod project_activity;
pub mod project_commands;
pub mod project_mcp;
pub mod project_open;
pub mod project_search;
pub mod project_transfer;
pub mod prs;
pub(crate) mod rate_limit_metrics;
pub mod rate_limit_scheduler;
pub mod remote_staged_mcp;
pub mod review_commands;
pub mod session_commands;
pub mod session_completion;
pub mod session_queue;
pub mod session_runner;
pub mod session_stream;
pub mod shell_env;
pub mod stagedctl_link;
pub mod store;
pub mod store_events;
mod tag_commands;
pub(crate) mod terminal_output;
pub mod timeline;
mod upstream_repair;
pub mod util_commands;
pub mod web_server;
pub mod window_commands;
pub(crate) mod workspace_setup;

#[cfg(test)]
mod board_load_bench;
#[cfg(test)]
mod note_versions_seed;
#[cfg(test)]
pub mod test_utils;

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use store::Store;
use tauri::{Emitter, Manager};

// =============================================================================
// Managed state
// =============================================================================

/// Holds the database path and optional incompatibility info detected
/// at startup. When `needs_reset` is `Some`, the store has not been
/// created yet — the frontend shows a confirmation dialog and then
/// calls `confirm_reset_store` to proceed.
struct DbState {
    db_path: PathBuf,
    needs_reset: Mutex<Option<StoreIncompatibility>>,
}

pub(crate) fn preferences_store_path_buf() -> Option<PathBuf> {
    crate::paths::data_dir().map(|d| d.join("preferences.json"))
}

/// Structured info about a database incompatibility, passed to the frontend.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StoreIncompatibility {
    /// The app version that last used the database (e.g. "0.1.0").
    db_app_version: String,
    /// The version of this build (e.g. "0.2.0").
    app_version: String,
    /// Whether the user can reset, or must update the app instead.
    /// "needs_reset" = old DB, offer wipe. "too_new" = newer DB, suggest update.
    kind: String,
}

// =============================================================================
// Frontend-facing types (enriched views of store models)
// =============================================================================

/// Branch enriched with its workdir path (if any).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchWithWorkdir {
    pub id: String,
    pub project_id: String,
    pub project_repo_id: Option<String>,
    pub branch_name: String,
    pub base_branch: String,
    pub pr_number: Option<u64>,
    pub branch_type: store::BranchType,
    pub workspace_name: Option<String>,
    pub workstation_id: Option<u64>,
    pub workspace_status: Option<store::WorkspaceStatus>,
    pub pr_state: Option<String>,
    pub pr_checks_status: Option<String>,
    pub pr_review_decision: Option<String>,
    pub pr_mergeable: Option<bool>,
    pub pr_draft: Option<bool>,
    pub pr_url: Option<String>,
    pub pr_updated_at: Option<i64>,
    pub pr_fetched_at: Option<i64>,
    pub pr_head_sha: Option<String>,
    pub pr_title: Option<String>,
    pub setup_complete: bool,
    /// The deferred push armed on the branch ("Push after current work"), as
    /// `push`, `force`, `push-no-verify` or `force-no-verify`; `None` when
    /// nothing is armed. See `store::DeferredPush`.
    pub deferred_push: Option<&'static str>,
    /// When the deferred push was armed (milliseconds since epoch).
    pub deferred_push_requested_at: Option<i64>,
    pub worktree_path: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Number of finalized commits (with a git SHA) on this branch.
    /// Only populated by `list_branches_for_project`; `None` elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_count: Option<u64>,
}

/// Result of polling a remote workspace's status.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PollWorkspaceResult {
    pub status: String,
    pub workstation_id: Option<u64>,
}

/// Commit info combining git data with our metadata.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitTimelineItem {
    /// DB id – present for pending commits so they can be deleted by id.
    pub id: Option<String>,
    pub sha: String,
    pub short_sha: String,
    pub subject: String,
    pub author: String,
    pub author_email: String,
    /// Unix seconds the UI renders. Branch commits carry author time (`%at`),
    /// which a rebase preserves, so a rewritten commit still shows when it was
    /// written; pending rows carry their DB `created_at`, and repo-browse
    /// listings carry committer time.
    pub timestamp: i64,
    /// Unix seconds the timeline *sorts* on — never rendered. Same as
    /// `timestamp`, except that branch commits clamp it so it can't decrease in
    /// branch order (see `timeline::clamp_commit_sort_timestamps`): a
    /// cherry-picked commit keeps a week-old author date that would otherwise
    /// sort it above the commit it follows.
    pub sort_timestamp: i64,
    /// Position in git's topological order (0 = oldest on the branch).
    /// Used as a tiebreaker when multiple commits share the same second-level timestamp.
    pub order: i64,
    pub session_id: Option<String>,
    pub session_status: Option<String>,
    pub completion_reason: Option<String>,
    /// The session's `error_message`, for the copy a failed row shows (a
    /// deleted workstation reads differently from a crash).
    pub session_error_message: Option<String>,
    /// Kind of the git pipeline behind this row's session. Only set on pending
    /// rows: it is how the frontend tells a queued/running rebase or squash
    /// apart from a plain commit session, since the subject is a display label
    /// an agent-pushed ACP title can replace mid-pipeline.
    pub pipeline_kind: Option<store::PipelineKind>,
    pub rate_limit_resets_at: Option<String>,
    pub rate_limit_kind: Option<String>,
    /// The session's `Session::will_auto_resume`: the row's Resume button
    /// reads "Resume now" only when a resume is coming anyway.
    pub will_auto_resume: bool,
    /// Whether this commit was authored by the current git user.
    pub is_own_commit: bool,
}

/// Note with session status resolved.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteTimelineItem {
    pub id: String,
    pub title: String,
    pub content: String,
    pub session_id: Option<String>,
    pub session_status: Option<String>,
    pub completion_reason: Option<String>,
    /// The session's `error_message`, for the copy a failed row shows (a
    /// deleted workstation reads differently from a crash).
    pub session_error_message: Option<String>,
    pub rate_limit_resets_at: Option<String>,
    pub rate_limit_kind: Option<String>,
    /// The session's `Session::will_auto_resume`: the row's Resume button
    /// reads "Resume now" only when a resume is coming anyway.
    pub will_auto_resume: bool,
    /// The session is a `detached` remote note session Staged is still
    /// working on — the dead-session sweep is polling the workstation for
    /// its note, or an instance is storing the note it found — so the row
    /// says "no note created yet" rather than reporting a failure.
    pub is_polling_for_note: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
    pub suggested_next_commit_step: Option<String>,
    pub suggested_next_note_step: Option<String>,
    /// `None` for session-produced notes, `"written"` for user-authored ones —
    /// the frontend routes the latter to the editor instead of the viewer.
    pub subtype: Option<String>,
    /// When the session's chat last got a reply it shows.
    pub last_chat_message_at: Option<i64>,
    /// When the user last read the session's chat (`sessions.chat_read_at`).
    pub chat_read_at: Option<i64>,
    /// When the user last opened the note (`notes.read_at`).
    pub read_at: Option<i64>,
}

/// Review with session status resolved.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewTimelineItem {
    pub id: String,
    pub commit_sha: String,
    pub scope: String,
    pub session_id: Option<String>,
    pub session_status: Option<String>,
    pub session_provider: Option<String>,
    pub completion_reason: Option<String>,
    /// The session's `error_message`, for the copy a failed row shows (a
    /// deleted workstation reads differently from a crash).
    pub session_error_message: Option<String>,
    pub rate_limit_resets_at: Option<String>,
    pub rate_limit_kind: Option<String>,
    /// The session's `Session::will_auto_resume`: the row's Resume button
    /// reads "Resume now" only when a resume is coming anyway.
    pub will_auto_resume: bool,
    pub title: Option<String>,
    /// Active non-`information` comments (what the detail view lists as comments).
    pub comment_count: usize,
    /// Active `information` comments (rendered as hold-to-reveal annotations).
    pub annotation_count: usize,
    /// Subset of `comment_count` typed `warning`.
    pub warning_count: usize,
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
}

/// Image with session status resolved.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageTimelineItem {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub session_id: Option<String>,
    pub session_status: Option<String>,
    pub completion_reason: Option<String>,
    pub rate_limit_resets_at: Option<String>,
    pub rate_limit_kind: Option<String>,
    pub created_at: i64,
}

/// Composite timeline for a branch.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchTimeline {
    pub commits: Vec<CommitTimelineItem>,
    pub notes: Vec<NoteTimelineItem>,
    pub reviews: Vec<ReviewTimelineItem>,
    pub images: Vec<ImageTimelineItem>,
    pub git_state: Option<git::BranchGitState>,
}

/// A repo badge enriched with clone-state for the home screen.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoHomeItem {
    #[serde(flatten)]
    pub badge: store::RepoBadge,
    /// Whether this repo has a local clone on disk.
    pub has_local_clone: bool,
}

/// Timeline of commits on a repo's default branch.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoDefaultBranchTimeline {
    pub commits: Vec<CommitTimelineItem>,
    pub default_branch: String,
}

// =============================================================================
// Helper — get the store or return a clear error
// =============================================================================

pub(crate) fn get_store(
    store: &tauri::State<'_, Mutex<Option<Arc<Store>>>>,
) -> Result<Arc<Store>, String> {
    store
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "Database not initialized — please reset from the startup prompt".into())
}

/// The registry is a parameter rather than a state read: at setup this runs
/// before the registry is managed.
#[allow(clippy::too_many_arguments)]
fn start_store_services(
    store: Arc<Store>,
    pr_scheduler: Arc<pr_poll_scheduler::PrPollScheduler>,
    rate_limit_scheduler: Arc<rate_limit_scheduler::RateLimitScheduler>,
    session_registry: Arc<session_runner::SessionRegistry>,
    action_executor: Arc<actions::ActionExecutor>,
    action_registry: Arc<actions::ActionRegistry>,
    app_handle: tauri::AppHandle,
) {
    background_sync::spawn(Arc::clone(&store), app_handle.clone());
    // Settles `disconnected` Blox sessions against their workstations; its
    // launch pass runs after startup recovery, below.
    session_runner::reconcile::install(
        Arc::clone(&store),
        Arc::clone(&session_registry),
        app_handle.clone(),
    );
    session_queue::sweep::spawn(
        Arc::clone(&store),
        Arc::clone(&session_registry),
        app_handle.clone(),
    );
    // The startup dead-owner recovery only helps the instance that restarts:
    // an instance that dies later leaves its sessions `running` in every other
    // window until some instance sweeps them.
    session_runner::spawn_dead_session_sweep(Arc::clone(&store), app_handle.clone());
    pr_poll_scheduler::spawn(pr_scheduler, Arc::clone(&store), app_handle.clone());
    // Guarded internally against double-spawn; today each process reaches this
    // helper once (setup with a compatible store, or the confirmed-reset path).
    rate_limit_scheduler::spawn(
        rate_limit_scheduler,
        store,
        session_registry,
        action_executor,
        action_registry,
        app_handle,
    );
}

// =============================================================================
// Store status commands
// =============================================================================

/// Returns null if the store is ready, or version info if a reset is needed.
#[tauri::command]
fn get_store_status(db_state: tauri::State<'_, DbState>) -> Option<StoreIncompatibility> {
    db_state.needs_reset.lock().unwrap().clone()
}

/// Open the store at `db_path` with the change feed attached, then run the
/// one-time legacy project status import
/// ([`Store::import_legacy_project_statuses`]). Both the launch and reset
/// paths open the store through here, so a fresh or reset database gets the
/// Status group too.
///
/// The import reads the frontend's `preferences.json` from beside the
/// database (where `preferences_store_path_buf` points in the app). Only a
/// missing file counts as no preferences; see [`read_legacy_preferences`].
/// The backend never writes that file. An import failure, or an unreadable
/// file, is logged, not fatal: the marker stays, so it retries next launch,
/// and meanwhile projects show their computed status.
fn open_store(
    db_path: &Path,
    tx: tokio::sync::broadcast::Sender<store::StoreChange>,
    session_feed: Arc<store::SessionFeed>,
) -> Result<Store, String> {
    let store = Store::new(db_path)
        .map_err(|e| e.to_string())?
        .with_change_sender(tx)
        .with_session_feed(session_feed);
    match read_legacy_preferences(&db_path.with_file_name("preferences.json")) {
        Ok(prefs) => {
            let options = store::parse_legacy_status_options(prefs.as_ref());
            if let Err(e) = store.import_legacy_project_statuses(&options) {
                log::error!("Legacy project status import failed; it will retry next launch: {e}");
            }
        }
        Err(e) => {
            log::error!(
                "Skipping the legacy project status import until preferences.json can be read; \
                 it will retry next launch: {e}"
            );
        }
    }
    Ok(store)
}

/// Read the frontend's `preferences.json` for the legacy status import.
///
/// `Ok(None)` only when the file doesn't exist (a fresh install never had
/// custom statuses). Any other read error, or a parse error, is `Err`: a
/// transient failure, or a half-written file from another instance saving
/// at that moment, must not import the seven defaults over a user's custom
/// list, since the import runs once and then drops every selection that
/// names a custom id.
fn read_legacy_preferences(path: &Path) -> Result<Option<serde_json::Value>, String> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("reading {}: {e}", path.display())),
    };
    serde_json::from_str(&contents)
        .map(Some)
        .map_err(|e| format!("parsing {}: {e}", path.display()))
}

/// Delete the old database and create a fresh store.
///
/// Called after the user confirms the reset dialog.
fn reset_store(
    db_state: &DbState,
    store_slot: &Mutex<Option<Arc<Store>>>,
    store_change_tx: &tokio::sync::broadcast::Sender<store::StoreChange>,
    session_feed: &Arc<store::SessionFeed>,
) -> Result<Option<Arc<Store>>, String> {
    // This guard is the reset claim. Holding it through file deletion, store
    // creation, and slot replacement makes concurrent confirmations serialize;
    // the loser observes `None` and must not delete the newly created store.
    let mut needs_reset = db_state.needs_reset.lock().unwrap();
    match needs_reset.as_ref() {
        None => return Ok(None),
        Some(info) if info.kind == "needs_reset" => {}
        Some(_) => {
            return Err(
                "Database was created by a newer Staged version and cannot be reset".to_string(),
            );
        }
    }

    store::remove_db_files(&db_state.db_path).map_err(|e| e.to_string())?;

    let store = Arc::new(open_store(
        &db_state.db_path,
        store_change_tx.clone(),
        Arc::clone(session_feed),
    )?);
    *store_slot.lock().unwrap() = Some(Arc::clone(&store));
    *needs_reset = None;
    Ok(Some(store))
}

/// Runs on the blocking pool: deleting the old database files and opening
/// the new store (schema and migrations) held the main thread as a
/// synchronous command. [`reset_store`] holds the reset claim throughout, so
/// two confirmations in flight still serialize. The state that is not an
/// `Arc` is looked up from the handle inside the closure.
#[tauri::command]
async fn confirm_reset_store(
    app_handle: tauri::AppHandle,
    pr_scheduler: tauri::State<'_, Arc<pr_poll_scheduler::PrPollScheduler>>,
    rate_limit_scheduler: tauri::State<'_, Arc<rate_limit_scheduler::RateLimitScheduler>>,
    session_registry: tauri::State<'_, Arc<session_runner::SessionRegistry>>,
    action_executor: tauri::State<'_, Arc<actions::ActionExecutor>>,
    action_registry: tauri::State<'_, Arc<actions::ActionRegistry>>,
) -> Result<(), String> {
    let pr_scheduler = Arc::clone(&pr_scheduler);
    let rate_limit_scheduler = Arc::clone(&rate_limit_scheduler);
    let session_registry = Arc::clone(&session_registry);
    let action_executor = Arc::clone(&action_executor);
    let action_registry = Arc::clone(&action_registry);
    tauri::async_runtime::spawn_blocking(move || {
        let db_state = app_handle.state::<DbState>();
        let store_slot = app_handle.state::<Mutex<Option<Arc<Store>>>>();
        let store_change_tx =
            app_handle.state::<tokio::sync::broadcast::Sender<store::StoreChange>>();
        let session_stream = app_handle.state::<Arc<session_stream::SessionStreamHub>>();
        if let Some(store) = reset_store(
            &db_state,
            &store_slot,
            &store_change_tx,
            session_stream.feed(),
        )? {
            start_store_services(
                store,
                pr_scheduler,
                rate_limit_scheduler,
                session_registry,
                action_executor,
                action_registry,
                app_handle.clone(),
            );
            // Every window owns its prompt state. Tell peers to dismiss it after
            // the shared backend store has been replaced successfully.
            if let Err(error) = app_handle.emit("store-reset-completed", ()) {
                log::warn!("Failed to broadcast store reset completion: {error}");
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("confirm_reset_store task failed: {e}"))?
}

// =============================================================================
// Project commands
// =============================================================================

/// A store read, run on the blocking pool. The projects store refetches this
/// on every project and branch change, so as a synchronous command it parked
/// the main thread, and so the window, behind whatever held the store.
///
/// As for [`create_project`], nothing but the store handle lookup may run
/// inline: the same goes for every command in `OFFLOADED_COMMANDS`.
#[tauri::command]
async fn list_projects(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
) -> Result<Vec<store::Project>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || store.list_projects().map_err(|e| e.to_string()))
        .await
        .map_err(|e| format!("list_projects task failed: {e}"))?
}

/// Creates a project through [`project_commands::create_project_and_setup`],
/// the body shared with the web/control `dispatch` arm. Blocking: it writes
/// to the store, creates the project directory, asks `gh` for the default
/// branch when none was prefetched, and on the first remote create of the
/// process looks `sq` up through a login shell. Nothing but the store handle
/// lookup runs inline here: an `async fn` command runs on a runtime worker,
/// where a store lock wait or a child process would stall timers and event
/// sockets instead.
#[allow(clippy::too_many_arguments)]
#[tauri::command(rename_all = "camelCase")]
async fn create_project(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    app_handle: tauri::AppHandle,
    name: String,
    github_repo: Option<String>,
    location: Option<String>,
    subpath: Option<String>,
    branch_name: Option<String>,
    pr_number: Option<u64>,
    default_branch: Option<String>,
    head_repo: Option<String>,
) -> Result<store::Project, String> {
    let store = get_store(&store)?;
    let request = project_commands::CreateProjectRequest {
        name,
        github_repo,
        location,
        subpath,
        branch_name,
        pr_number,
        default_branch,
        head_repo,
        // Made in the app: no control actor, and the form writes the pull
        // request note itself.
        created_by: None,
        pr_note: None,
    };
    tauri::async_runtime::spawn_blocking(move || {
        project_commands::create_project_and_setup(app_handle, store, request)
    })
    .await
    .map_err(|e| format!("create_project task failed: {e}"))?
}

/// Rename a project in place. Only the stored name changes; see
/// [`project_commands::rename_project_impl`]. A store write and a read, run
/// on the blocking pool so a wait on the store lock does not freeze the
/// window.
#[tauri::command(rename_all = "camelCase")]
async fn rename_project(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    project_id: String,
    name: String,
) -> Result<store::Project, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        project_commands::rename_project_impl(&store, &project_id, &name)
    })
    .await
    .map_err(|e| format!("rename_project task failed: {e}"))?
}

/// A store read, run on the blocking pool like [`list_projects`]: the
/// frontend asks for it once per project at launch and again on every
/// project change.
#[tauri::command(rename_all = "camelCase")]
async fn list_project_repos(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    project_id: String,
) -> Result<Vec<store::ProjectRepo>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store
            .list_project_repos(&project_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("list_project_repos task failed: {e}"))?
}

/// Every project's repo list in one reply, keyed by project id: what
/// [`list_project_repos`] returns for each project, for the views that show
/// all of them at once. On the blocking pool like [`list_project_repos`].
#[tauri::command]
async fn list_project_repos_by_project(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
) -> Result<std::collections::BTreeMap<String, Vec<store::ProjectRepo>>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        project_commands::list_project_repos_by_project_impl(&store)
    })
    .await
    .map_err(|e| format!("list_project_repos_by_project task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn list_recent_repos(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    limit: Option<usize>,
) -> Result<Vec<store::RecentRepo>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let effective_limit = limit.unwrap_or(10);
        store
            .list_recent_repos(effective_limit)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("list_recent_repos task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn get_suggested_repos(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    project_id: String,
    limit: Option<usize>,
) -> Result<Vec<store::SuggestedRepo>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store
            .get_suggested_repos_for_project(&project_id, limit.unwrap_or(5))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("get_suggested_repos task failed: {e}"))?
}

#[allow(clippy::too_many_arguments)]
#[tauri::command(rename_all = "camelCase")]
async fn add_project_repo(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    app_handle: tauri::AppHandle,
    project_id: String,
    github_repo: String,
    branch_name: Option<String>,
    subpath: Option<String>,
    set_as_primary: Option<bool>,
    pr_number: Option<u64>,
    default_branch: Option<String>,
    head_repo: Option<String>,
) -> Result<store::ProjectRepo, String> {
    let store = get_store(&store)?;
    project_commands::add_project_repo_and_setup(
        app_handle,
        store,
        project_id,
        project_commands::AddProjectRepoRequest {
            github_repo,
            branch_name,
            subpath,
            set_as_primary,
            reason: None,
            pr_number,
            default_branch,
            head_repo,
            // The form writes the pull request note itself.
            pr_note: None,
            refuse_branch_in_use: false,
        },
    )
    .await
}

#[tauri::command(rename_all = "camelCase")]
async fn clear_project_repo_reason(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    project_repo_id: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store
            .clear_project_repo_reason(&project_repo_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("clear_project_repo_reason task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn remove_project_repo(
    app_handle: tauri::AppHandle,
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    executor: tauri::State<'_, Arc<actions::ActionExecutor>>,
    registry: tauri::State<'_, Arc<actions::ActionRegistry>>,
    session_registry: tauri::State<'_, Arc<session_runner::SessionRegistry>>,
    project_id: String,
    project_repo_id: String,
) -> Result<(), String> {
    let services = branch_teardown::TeardownServices {
        store: get_store(&store)?,
        action_executor: Arc::clone(&executor),
        action_registry: Arc::clone(&registry),
        session_registry: Arc::clone(&session_registry),
        app_handle,
    };
    branch_teardown::remove_project_repo_impl(services, project_id, project_repo_id).await
}

#[tauri::command(rename_all = "camelCase")]
async fn set_primary_project_repo(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    project_id: String,
    project_repo_id: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let repo = store
            .get_project_repo(&project_repo_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Project repo not found: {project_repo_id}"))?;
        store
            .set_primary_project_repo(&project_id, &project_repo_id)
            .map_err(|e| e.to_string())?;
        let project = store
            .get_project(&project_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Project not found: {project_id}"))?;
        store
            .update_project(
                &project_id,
                &project.name,
                Some(&repo.github_repo),
                &project.location,
                repo.subpath.as_deref(),
            )
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("set_primary_project_repo task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn update_project_repo_branch_name(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    project_id: String,
    project_repo_id: String,
    branch_name: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let trimmed = branch_name.trim();
        if trimmed.is_empty() {
            return Err("Branch name is required".to_string());
        }
        store
            .update_project_repo_branch_name(&project_id, &project_repo_id, trimmed)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("update_project_repo_branch_name task failed: {e}"))?
}

#[tauri::command]
async fn delete_project(
    app_handle: tauri::AppHandle,
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    executor: tauri::State<'_, Arc<actions::ActionExecutor>>,
    registry: tauri::State<'_, Arc<actions::ActionRegistry>>,
    session_registry: tauri::State<'_, Arc<session_runner::SessionRegistry>>,
    id: String,
) -> Result<(), String> {
    let services = branch_teardown::TeardownServices {
        store: get_store(&store)?,
        action_executor: Arc::clone(&executor),
        action_registry: Arc::clone(&registry),
        session_registry: Arc::clone(&session_registry),
        app_handle,
    };
    branch_teardown::delete_project_impl(services, id).await
}

// =============================================================================
// Repo badge commands
// =============================================================================

/// A store read, run on the blocking pool like [`list_projects`].
#[tauri::command]
async fn get_all_repo_badges(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
) -> Result<Vec<store::RepoBadge>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store.list_repo_badges().map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("get_all_repo_badges task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn delete_repo_badge(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    github_repo: String,
    subpath: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store
            .delete_repo_badge(&github_repo, &subpath)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("delete_repo_badge task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn update_repo_badge(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    github_repo: String,
    subpath: String,
    short_name: String,
    hue: f64,
) -> Result<store::RepoBadge, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let short_name = short_name.trim().to_string();
        if short_name.is_empty() || short_name.len() > 6 {
            return Err("Short name must be 1-6 characters".into());
        }
        if !short_name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.')
        {
            return Err("Short name must be lowercase alphanumeric (dots allowed)".into());
        }
        if short_name.chars().filter(|&c| c == '.').count() > 1
            || short_name.starts_with('.')
            || short_name.ends_with('.')
        {
            return Err("Short name may contain at most one dot, not at start or end".into());
        }
        if !(0.0..=360.0).contains(&hue) {
            return Err("Hue must be between 0 and 360".into());
        }

        // Check if another badge already uses this short name.
        if let Some(existing) = store
            .get_repo_badge_by_short_name(&short_name)
            .map_err(|e| e.to_string())?
        {
            let is_same_badge = existing.github_repo == github_repo && existing.subpath == subpath;
            if !is_same_badge {
                let owner = if existing.subpath.is_empty() {
                    existing.github_repo.clone()
                } else {
                    format!("{} ({})", existing.github_repo, existing.subpath)
                };
                return Err(format!(
                    "Short name '{}' is already used by {}",
                    short_name, owner
                ));
            }
        }

        store
            .update_repo_badge(&github_repo, &subpath, &short_name, hue)
            .map_err(|e| e.to_string())?;
        store
            .get_repo_badge(&github_repo, &subpath)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "Badge not found after update for {}/{}",
                    github_repo, subpath
                )
            })
    })
    .await
    .map_err(|e| format!("update_repo_badge task failed: {e}"))?
}

/// Runs [`pin_repo_impl`] on the blocking pool. As a synchronous command it
/// held the main thread, and so the window, through the pin write and the
/// default-branch backfill. Like [`create_project`], nothing but the store
/// handle lookup may run inline here.
#[tauri::command(rename_all = "camelCase")]
async fn pin_repo(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    github_repo: String,
    subpath: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || pin_repo_impl(&store, &github_repo, &subpath))
        .await
        .map_err(|e| format!("pin_repo task failed: {e}"))?
}

/// The body of [`pin_repo`], shared with the web arm. Blocking: after the pin
/// write, a badge with no default branch has it backfilled, which asks git or
/// `gh`.
pub(crate) fn pin_repo_impl(
    store: &Arc<Store>,
    github_repo: &str,
    subpath: &str,
) -> Result<(), String> {
    store
        .pin_repo(github_repo, subpath)
        .map_err(|e| e.to_string())?;

    // Backfill default_branch if not yet detected
    if let Ok(Some(badge)) = store.get_repo_badge(github_repo, subpath) {
        if badge.default_branch.is_none() {
            if let Err(e) = detect_and_store_default_branch(store, github_repo, subpath) {
                log::warn!("[pin_repo] failed to backfill default_branch: {e}");
            }
        }
    }

    Ok(())
}

#[tauri::command(rename_all = "camelCase")]
async fn unpin_repo(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    github_repo: String,
    subpath: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store
            .unpin_repo(&github_repo, &subpath)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("unpin_repo task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn reorder_pinned_repos(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    ordered_keys: Vec<(String, String)>,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store
            .reorder_pinned_repos(&ordered_keys)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("reorder_pinned_repos task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn list_repos_for_home(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
) -> Result<Vec<RepoHomeItem>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let badges = store.list_repos_for_home().map_err(|e| e.to_string())?;
        let items: Vec<RepoHomeItem> = badges
            .into_iter()
            .map(|badge| {
                let has_local_clone = crate::paths::clone_path_for(&badge.github_repo)
                    .map(|p| p.join(".git").exists())
                    .unwrap_or(false);
                RepoHomeItem {
                    badge,
                    has_local_clone,
                }
            })
            .collect();
        Ok(items)
    })
    .await
    .map_err(|e| format!("list_repos_for_home task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn set_repo_default_branch(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    github_repo: String,
    subpath: String,
    default_branch: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store
            .set_default_branch(&github_repo, &subpath, &default_branch)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("set_repo_default_branch task failed: {e}"))?
}

/// Detect the default branch for a repo, cache it in repo_badges, and return it.
///
/// Fallback chain:
/// 1. Stored value in `repo_badges.default_branch`
/// 2. `git remote show origin | grep "HEAD branch"` on the local clone
/// 3. Local ref check for `origin/main` then `origin/master`
/// 4. `"main"` as the ultimate fallback
pub(crate) fn detect_and_store_default_branch(
    store: &Arc<Store>,
    github_repo: &str,
    subpath: &str,
) -> Result<String, String> {
    // 1. Check stored value first
    if let Ok(Some(badge)) = store.get_repo_badge(github_repo, subpath) {
        if let Some(ref branch) = badge.default_branch {
            return Ok(branch.clone());
        }
    }

    // 2. Try detecting from the local clone
    let branch = if let Some(clone_path) = crate::paths::clone_path_for(github_repo) {
        if clone_path.exists() {
            git::detect_default_branch_from_remote(&clone_path)
                .unwrap_or_else(|_| "main".to_string())
        } else {
            // No local clone — fall back to GitHub API
            git::detect_default_branch_for_repo(github_repo).unwrap_or_else(|_| "main".to_string())
        }
    } else {
        git::detect_default_branch_for_repo(github_repo).unwrap_or_else(|_| "main".to_string())
    };

    // 3. Cache the result in repo_badges (best-effort — badge may not exist yet)
    if let Err(e) = store.set_default_branch(github_repo, subpath, &branch) {
        log::warn!("[detect_default_branch] failed to cache default_branch for {github_repo}: {e}");
    }

    Ok(branch)
}

#[tauri::command(rename_all = "camelCase")]
async fn detect_default_branch(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    github_repo: String,
    subpath: String,
) -> Result<String, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        detect_and_store_default_branch(&store, &github_repo, &subpath)
    })
    .await
    .map_err(|e| format!("detect_default_branch task failed: {e}"))?
}

/// Get the commit timeline for a repo's default branch from its local clone.
#[tauri::command(rename_all = "camelCase")]
async fn get_repo_default_branch_timeline(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    github_repo: String,
    subpath: String,
    limit: Option<usize>,
) -> Result<RepoDefaultBranchTimeline, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let default_branch = detect_and_store_default_branch(&store, &github_repo, &subpath)?;
        let clone_path = crate::paths::clone_path_for(&github_repo)
            .ok_or_else(|| "Cannot determine clone path".to_string())?;
        if !clone_path.join(".git").exists() {
            return Err(format!(
                "No local clone found for {github_repo}. Clone the repo first."
            ));
        }

        let max_count = limit.unwrap_or(50);
        let origin_ref = format!("origin/{default_branch}");
        let limit_arg = format!("-{max_count}");
        let output = git::cli_run(
            &clone_path,
            &[
                "log",
                &limit_arg,
                git::BRANCH_COMMIT_LOG_FORMAT,
                &origin_ref,
            ],
        )
        .map_err(|e| format!("Failed to get commits for {github_repo}: {e}"))?;

        let mut commits: Vec<CommitTimelineItem> = output
            .lines()
            .enumerate()
            .filter_map(|(i, line)| {
                let fields = git::parse_branch_commit_line(line)?;
                Some(CommitTimelineItem {
                    id: None,
                    sha: fields.sha.to_string(),
                    short_sha: fields.short_sha.to_string(),
                    subject: fields.subject.to_string(),
                    author: fields.author.to_string(),
                    author_email: fields.author_email.to_string(),
                    // Committer time: this listing never interleaves with notes,
                    // so it has no reason to prefer the rebase-stable clock.
                    timestamp: fields.committer_timestamp,
                    sort_timestamp: fields.committer_timestamp,
                    order: (max_count - 1 - i) as i64,
                    session_id: None,
                    session_status: None,
                    completion_reason: None,
                    session_error_message: None,
                    pipeline_kind: None,
                    rate_limit_resets_at: None,
                    rate_limit_kind: None,
                    will_auto_resume: false,
                    is_own_commit: false,
                })
            })
            .collect();

        // Mark commits by current user
        let identity_name = git::cli_run(&clone_path, &["config", "user.name"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let identity_email = git::cli_run(&clone_path, &["config", "user.email"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if identity_name.is_some() || identity_email.is_some() {
            for commit in &mut commits {
                // Simple name/email match
                if let Some(ref name) = identity_name {
                    if commit.author.eq_ignore_ascii_case(name) {
                        commit.is_own_commit = true;
                        continue;
                    }
                }
                if let Some(ref email) = identity_email {
                    if commit.author_email.eq_ignore_ascii_case(email) {
                        commit.is_own_commit = true;
                    }
                }
            }
        }

        Ok(RepoDefaultBranchTimeline {
            commits,
            default_branch,
        })
    })
    .await
    .map_err(|e| format!("get_repo_default_branch_timeline task failed: {e}"))?
}

/// Clone a repo locally that has only been used remotely, then detect its default branch.
#[tauri::command(rename_all = "camelCase")]
async fn clone_repo_locally(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    app_handle: tauri::AppHandle,
    github_repo: String,
) -> Result<String, String> {
    let store = get_store(&store)?;
    let github_repo_clone = github_repo.clone();
    let store_clone = Arc::clone(&store);

    let clone_path = tauri::async_runtime::spawn_blocking(move || {
        git::ensure_local_clone(&github_repo_clone).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Clone task failed: {e}"))??;

    // Detect and cache the default branch
    let default_branch = {
        let store_ref = Arc::clone(&store_clone);
        let github_repo_ref = github_repo.clone();
        let clone_path_ref = clone_path.clone();
        tauri::async_runtime::spawn_blocking(move || {
            // `git remote show origin` on a fresh local clone is the canonical
            // source of truth for the default branch, so a successful detection
            // here should overwrite any pre-clone guess (which may be the
            // `"main"` fallback from `detect_and_store_default_branch`).
            match git::detect_default_branch_from_remote(&clone_path_ref) {
                Ok(branch) => {
                    let badges = store_ref.list_repo_badges().unwrap_or_default();
                    for badge in &badges {
                        if badge.github_repo == github_repo_ref {
                            if let Err(e) = store_ref.set_default_branch(
                                &github_repo_ref,
                                &badge.subpath,
                                &branch,
                            ) {
                                log::warn!(
                                    "[clone_repo_locally] failed to set default_branch for {} ({}): {e}",
                                    github_repo_ref,
                                    badge.subpath
                                );
                            }
                        }
                    }
                    branch
                }
                Err(_) => "main".to_string(),
            }
        })
        .await
        .map_err(|e| format!("Default branch detection failed: {e}"))?
    };

    // Emit event so frontend can refresh
    web_server::emit_to_all(&app_handle, "repo-cloned", github_repo);

    Ok(default_branch)
}

/// Return the canonical absolute path where a repo's local clone lives.
///
/// This is the same path used by `ensure_local_clone` and background sync,
/// regardless of whether the clone currently exists on disk. The frontend
/// uses this for "Open in…" and "Copy Path" actions on pinned repo cards.
#[tauri::command(rename_all = "camelCase")]
fn get_repo_clone_path(github_repo: String) -> Result<String, String> {
    let path = crate::paths::clone_path_for(&github_repo)
        .ok_or_else(|| "Cannot determine clone path (no home directory)".to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

/// Build the prompt for AI short name generation.
fn build_badge_prompt(
    existing_badges: &[store::RepoBadge],
    new_repos: &[(String, String)],
) -> String {
    let mut prompt = String::from(
        "Generate short badge names for GitHub repositories. Each name must be:\n\
         - Max 6 characters\n\
         - Lowercase alphanumeric, may contain a single dot when combining components to make separation clear\n\
         - Unique across all existing and new names\n\
         - A recognizable abbreviation of the most distinguishing part\n\n\
         Examples of good shortenings:\n\
         block/goose → goose\n\
         block/builderbot → bbot\n\
         square/square → sq\n\
         block/mark → mark\n\
         cashapp/redwood → rdwd\n\
         block/bitkey → btky\n\
         block/wallet (apps/server) → wlt.sv\n\
         block/wallet (apps/mobile) → wlt.mb\n\
         block/goose (ui) → gse.ui\n\
         block/builderbot (apps/staged) → staged\n",
    );

    if !existing_badges.is_empty() {
        prompt.push_str("\nAlready assigned (do NOT reuse these names):\n");
        for b in existing_badges {
            if b.subpath.is_empty() {
                prompt.push_str(&format!("{} → {}\n", b.github_repo, b.short_name));
            } else {
                prompt.push_str(&format!(
                    "{} ({}) → {}\n",
                    b.github_repo, b.subpath, b.short_name
                ));
            }
        }
    }

    prompt.push_str("\nGenerate names for:\n");
    for (repo, subpath) in new_repos {
        if subpath.is_empty() {
            prompt.push_str(&format!("{}\n", repo));
        } else {
            prompt.push_str(&format!("{} ({})\n", repo, subpath));
        }
    }

    prompt.push_str(
        "\nRespond with ONLY a JSON object mapping each input to its short name. \
         Use the exact input strings as keys. Example:\n\
         {\"block/builderbot\": \"bbot\", \"block/wallet (apps/server)\": \"wlt.sv\"}\n",
    );

    prompt
}

fn find_badge_agent(provider: Option<&str>) -> Option<acp_client::AcpAgent> {
    if let Some(provider) = provider
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
    {
        let agent = acp_client::find_acp_agent_by_id(provider);
        if agent.is_none() {
            log::warn!("[repo_badges] selected badge-name provider `{provider}` is unavailable");
        }
        return agent;
    }

    let provider = session_commands::discover_preferred_provider_id(None)?;
    acp_client::find_acp_agent_by_id(&provider)
}

/// Try to generate short names via ACP. Returns a map from "repo" or "repo (subpath)" to short name.
async fn ai_generate_short_names(
    existing_badges: &[store::RepoBadge],
    new_repos: &[(String, String)],
    provider: Option<&str>,
) -> Option<std::collections::HashMap<String, String>> {
    // Agent lookup goes through login shells, so it runs on the blocking pool.
    let provider = provider.map(str::to_owned);
    let agent = tauri::async_runtime::spawn_blocking(move || find_badge_agent(provider.as_deref()))
        .await
        .ok()??;
    let prompt = build_badge_prompt(existing_badges, new_repos);
    let working_dir = std::env::temp_dir();
    let interpreter_env_snapshot = crate::shell_env::home_env_vars_with_extended_path(
        crate::session_runner::shell_env_cache().as_ref(),
    )
    .await;

    let response = acp_client::run_acp_prompt_with_interpreter_env_snapshot(
        &agent,
        &working_dir,
        &prompt,
        interpreter_env_snapshot,
    )
    .await
    .ok()?;

    // Extract JSON from response (may be wrapped in markdown code fences)
    let json_str = response
        .trim()
        .strip_prefix("```json")
        .or_else(|| response.trim().strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .unwrap_or(response.trim());

    let parsed: std::collections::HashMap<String, String> = serde_json::from_str(json_str).ok()?;

    // Validate all values: max 6 chars, lowercase alphanumeric + at most one dot
    let valid = parsed
        .into_iter()
        .filter(|(_, name)| {
            !name.is_empty()
                && name.len() <= 6
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.')
                && name.chars().filter(|&c| c == '.').count() <= 1
                && !name.starts_with('.')
                && !name.ends_with('.')
        })
        .collect::<std::collections::HashMap<_, _>>();

    if valid.is_empty() {
        None
    } else {
        Some(valid)
    }
}

#[tauri::command(rename_all = "camelCase")]
async fn ensure_repo_badges(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    repos: Vec<(String, String)>,
    provider: Option<String>,
) -> Result<Vec<store::RepoBadge>, String> {
    let store = get_store(&store)?;

    // The store work runs on the blocking pool, on either side of the AI
    // call: the reads that sort the repos into those with a badge and those
    // without, then the writes for the names that came back.
    struct Sorted {
        all_badges: Vec<store::RepoBadge>,
        existing_hues: Vec<f64>,
        existing: Vec<store::RepoBadge>,
        missing: Vec<(String, String)>,
    }
    let sorted = {
        let store = Arc::clone(&store);
        crate::store::store_blocking(move || -> Result<Sorted, String> {
            let all_badges = store.list_repo_badges().map_err(|e| e.to_string())?;
            let existing_hues = store.list_badge_hues().map_err(|e| e.to_string())?;
            // Separate existing badges from repos that need generation
            let mut existing = Vec::new();
            let mut missing = Vec::new();
            for (github_repo, subpath) in repos {
                if let Some(badge) = store
                    .get_repo_badge(&github_repo, &subpath)
                    .map_err(|e| e.to_string())?
                {
                    existing.push(badge);
                } else {
                    missing.push((github_repo, subpath));
                }
            }
            Ok(Sorted {
                all_badges,
                existing_hues,
                existing,
                missing,
            })
        })
        .await
        .map_err(|e| format!("ensure_repo_badges task failed: {e}"))??
    };
    let Sorted {
        all_badges,
        existing_hues,
        existing: mut result,
        missing,
    } = sorted;

    if missing.is_empty() {
        return Ok(result);
    }

    // Try AI generation for all missing repos at once
    let ai_names = ai_generate_short_names(&all_badges, &missing, provider.as_deref()).await;

    crate::store::store_blocking(move || {
        let mut new_hues = existing_hues;
        let mut new_taken: Vec<String> = all_badges.iter().map(|b| b.short_name.clone()).collect();
        for (github_repo, subpath) in &missing {
            let subpath_str = subpath.as_str();

            // Look up AI-generated name by the key format used in the prompt
            let ai_key = if subpath.is_empty() {
                github_repo.clone()
            } else {
                format!("{} ({})", github_repo, subpath)
            };

            let short_name = ai_names
                .as_ref()
                .and_then(|names| names.get(&ai_key))
                .filter(|name| !new_taken.contains(name))
                .cloned()
                .unwrap_or_else(|| {
                    store::fallback_short_name(github_repo, subpath_str, &new_taken)
                });

            let hue = store::next_hue(&new_hues);
            let badge = store::RepoBadge {
                github_repo: github_repo.clone(),
                subpath: subpath.to_string(),
                short_name: short_name.clone(),
                hue,
                created_at: store::now_timestamp(),
                pinned: false,
                pin_sort_order: None,
                default_branch: None,
            };
            match store.create_repo_badge(&badge) {
                Ok(()) => {
                    new_taken.push(short_name);
                    new_hues.push(hue);
                    result.push(badge);
                }
                Err(_) => {
                    // Race: another call created the badge concurrently.
                    // Re-fetch the authoritative row from the database.
                    let existing = store
                        .get_repo_badge(github_repo, subpath_str)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| {
                            format!(
                                "Failed to create or find badge for {}/{}",
                                github_repo, subpath
                            )
                        })?;
                    result.push(existing);
                }
            }
        }
        Ok(result)
    })
    .await
    .map_err(|e| format!("ensure_repo_badges task failed: {e}"))?
}

// =============================================================================
// Repo Actions commands
// =============================================================================

fn get_or_create_project_action_context(
    store: &Arc<Store>,
    project_id: &str,
) -> Result<store::models::ActionContext, String> {
    let project = store
        .get_project(project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Project not found: {project_id}"))?;
    let repo = project
        .primary_repo()
        .ok_or_else(|| "Project has no repository attached".to_string())?;
    store
        .get_or_create_action_context(repo, project.subpath.as_deref())
        .map_err(|e| e.to_string())
}

#[tauri::command(rename_all = "camelCase")]
async fn list_project_actions(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    project_id: String,
    project_repo_id: Option<String>,
) -> Result<Vec<store::models::RepoAction>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let context = if let Some(repo_id) = project_repo_id {
            let repo = store
                .get_project_repo(&repo_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Project repo not found: {repo_id}"))?;
            store
                .get_or_create_action_context(&repo.github_repo, repo.subpath.as_deref())
                .map_err(|e| e.to_string())?
        } else {
            get_or_create_project_action_context(&store, &project_id)?
        };
        store
            .list_repo_actions(&context.id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("list_project_actions task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
#[allow(clippy::too_many_arguments)]
async fn update_project_action(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    action_id: String,
    name: String,
    command: String,
    action_type: String,
    sort_order: i32,
    pinned: bool,
    icon: Option<String>,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let action = store
            .get_repo_action(&action_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Action not found: {action_id}"))?;

        let updated = store::models::RepoAction {
            id: action.id,
            context_id: action.context_id,
            name,
            command,
            action_type: builderbot_actions::ActionType::parse(&action_type)
                .ok_or_else(|| format!("Invalid action type: {action_type}"))?,
            sort_order,
            run_detection_mode: action.run_detection_mode,
            pinned,
            icon,
            created_at: action.created_at,
            updated_at: store::now_timestamp(),
        };

        store
            .update_repo_action(&updated)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("update_project_action task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn delete_project_action(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    action_id: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store
            .delete_repo_action(&action_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("delete_project_action task failed: {e}"))?
}

#[tauri::command]
async fn list_action_contexts(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
) -> Result<Vec<store::models::ActionContext>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store.list_action_contexts().map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("list_action_contexts task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn list_repo_actions(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    github_repo: String,
    subpath: Option<String>,
) -> Result<Vec<store::models::RepoAction>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let context = store
            .get_or_create_action_context(&github_repo, subpath.as_deref())
            .map_err(|e| e.to_string())?;
        store
            .list_repo_actions(&context.id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("list_repo_actions task failed: {e}"))?
}

/// Every action context's actions in one read-only call — the bulk hydration
/// path for surfaces that render one card per repo.
///
/// Async and off to a blocking thread: a sync command runs on the main
/// thread, where waiting for the store's connection lock behind a busy writer
/// froze the whole window every time a wave of repo cards mounted.
#[tauri::command]
async fn list_all_repo_actions(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
) -> Result<Vec<store::models::RepoContextActions>, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store.list_all_repo_actions().map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("list_all_repo_actions task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
#[allow(clippy::too_many_arguments)]
async fn create_repo_action(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    github_repo: String,
    subpath: Option<String>,
    name: String,
    command: String,
    action_type: String,
    sort_order: i32,
    pinned: bool,
    icon: Option<String>,
) -> Result<store::models::RepoAction, String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        let context = store
            .get_or_create_action_context(&github_repo, subpath.as_deref())
            .map_err(|e| e.to_string())?;
        let parsed_type = builderbot_actions::ActionType::parse(&action_type)
            .ok_or_else(|| format!("Invalid action type: {action_type}"))?;
        let action =
            store::models::RepoAction::new(context.id, name, command, parsed_type, sort_order)
                .with_pinned(pinned)
                .with_icon(icon);
        store
            .create_repo_action(&action)
            .map_err(|e| e.to_string())?;
        Ok(action)
    })
    .await
    .map_err(|e| format!("create_repo_action task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn delete_all_repo_actions(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    context_id: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        store
            .delete_all_repo_actions(&context_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("delete_all_repo_actions task failed: {e}"))?
}

#[tauri::command(rename_all = "camelCase")]
async fn delete_action_context(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    context_id: String,
) -> Result<(), String> {
    let store = get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        // Look up the context before deleting so we can clean up the clone directory.
        let context = store
            .get_action_context(&context_id)
            .map_err(|e| e.to_string())?;

        store
            .delete_action_context(&context_id)
            .map_err(|e| e.to_string())?;

        // Clean up the git clone directory if no other action contexts reference the same repo.
        // This runs on a background thread so the UI isn't blocked by large repo deletions.
        if let Some(ctx) = context {
            let remaining = store
                .count_action_contexts_for_repo(&ctx.github_repo)
                .unwrap_or(1);
            if remaining == 0 {
                if let Some(clone_path) = crate::paths::clone_path_for(&ctx.github_repo) {
                    std::thread::spawn(move || {
                        if clone_path.exists() {
                            // Rename to a temporary path first so that concurrent filesystem
                            // activity (e.g. Spotlight indexing) doesn't cause "Directory not
                            // empty" errors during removal.
                            let trash_path = clone_path.with_extension("deleting");
                            let target = if std::fs::rename(&clone_path, &trash_path).is_ok() {
                                trash_path
                            } else {
                                clone_path.clone()
                            };
                            if let Err(e) = std::fs::remove_dir_all(&target) {
                                log::warn!(
                                    "Failed to remove clone directory {}: {e}",
                                    target.display()
                                );
                            }
                        }
                        // Try to remove the parent owner directory if it's now empty.
                        if let Some(parent) = clone_path.parent() {
                            let _ = std::fs::remove_dir(parent);
                        }
                    });
                }
            }
        }

        Ok(())
    })
    .await
    .map_err(|e| format!("delete_action_context task failed: {e}"))?
}

// =============================================================================
// Tauri App Setup
// =============================================================================

/// What the app menu handler should do with a menu event.
#[derive(Debug, PartialEq, Eq)]
enum MenuDispatch {
    /// Forward as this frontend event, addressed to the focused window.
    EmitToFocused(&'static str),
    /// Create a window here in the backend, with no project seed.
    OpenWindowUnseeded,
    /// Run the quit gate in the backend (`app_lifecycle::request_quit`).
    RequestQuit,
    /// Reveal a window in the backend (`app_lifecycle::show_a_window`).
    ShowWindow,
    /// Nothing to do — unknown item, or a window-scoped item with no target.
    Drop,
}

/// Route a menu item to its handler. Menu actions apply to the focused window
/// only — a broadcast would e.g. open settings in every window, or fire Delete
/// Project in each window against its own selected project.
///
/// With no window focused (every window minimized — reachable on macOS, where
/// the app menu stays live) window-scoped items drop, like a disabled menu item:
/// routing them to an arbitrary minimized window would open settings invisibly,
/// or delete whichever project that window happened to have selected. New Window
/// is the exception. It's exactly what a user reaches for when nothing is
/// visible, and it only round-trips through the frontend to inherit the opener's
/// selected project — with no opener there is nothing to inherit, so the backend
/// can just create it. That also un-strands the other items: the new window is
/// focused, so Settings/Find/zoom route normally again.
fn dispatch_menu_event(id: &str, has_focused_window: bool) -> MenuDispatch {
    // Lifecycle items are app-scoped and handled in the backend, focus or no
    // focus — every window being hidden is exactly when `Window ▸ Staged` and a
    // gateable `Cmd+Q` matter most.
    match id {
        app_lifecycle::QUIT_MENU_ID => return MenuDispatch::RequestQuit,
        app_lifecycle::SHOW_WINDOW_MENU_ID => return MenuDispatch::ShowWindow,
        _ => {}
    }

    let event_name = match id {
        "new_window" => "menu:new-window",
        "settings" => "menu:settings",
        "find" => "menu:find",
        "find_next" => "menu:find-next",
        "find_previous" => "menu:find-previous",
        "delete_project" => "menu:delete-project",
        "zoom_in" => "menu:zoom-in",
        "zoom_out" => "menu:zoom-out",
        "zoom_reset" => "menu:zoom-reset",
        _ => return MenuDispatch::Drop,
    };

    if has_focused_window {
        MenuDispatch::EmitToFocused(event_name)
    } else if id == "new_window" {
        MenuDispatch::OpenWindowUnseeded
    } else {
        MenuDispatch::Drop
    }
}

/// The store as the media handlers reach it: looked up when a file is not in
/// the media index yet, and a 503 while there is none (before a reset is
/// confirmed).
fn media_store_source(app: tauri::AppHandle) -> Arc<note_media::serving::StoreSource> {
    Arc::new(move || {
        app.try_state::<Mutex<Option<Arc<Store>>>>()
            .and_then(|slot| slot.lock().unwrap().clone())
            .ok_or(tauri::http::StatusCode::SERVICE_UNAVAILABLE)
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Note media reaches the webview two ways (see `note_media::stream`):
    // video over a loopback listener, everything else, and video when that
    // listener is unavailable, over the `staged-media` protocol. Both find
    // files through one index, so the store is asked once per file. The
    // listener is bound here, ahead of the builder, because its address goes
    // to the page in an initialization script, and windows are built before
    // `setup` runs; it starts answering in `setup`. The script names the
    // address only to the app's own pages, whose origin the config decides.
    let context = tauri::generate_context!();
    let media_index = Arc::new(note_media::serving::MediaIndex::default());
    let media_stream = note_media::stream::MediaStream::bind();
    let protocol_index = Arc::clone(&media_index);

    tauri::Builder::default()
        .plugin(note_media::stream::plugin(
            media_stream.as_ref().ok(),
            &note_media::stream::page_origins(context.config()),
        ))
        .register_asynchronous_uri_scheme_protocol(
            "staged-media",
            move |context, request, responder| {
                let store = media_store_source(context.app_handle().clone());
                let index = Arc::clone(&protocol_index);
                tauri::async_runtime::spawn_blocking(move || {
                    responder.respond(note_media::serving::response(&index, &*store, request));
                });
            },
        )
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init())
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_state_flags(
                    // Restore everything except visibility — the frontend
                    // calls window.show() after the theme is applied to
                    // avoid a flash of wrong-colored background.
                    tauri_plugin_window_state::StateFlags::all()
                        & !tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                // Only track the main window. Secondary `win-*` windows get
                // fresh labels each launch, so persisting their geometry would
                // accumulate stale entries in the state file that are never
                // restored — they are placed by cascade instead (see
                // `window_commands::new_window`).
                .with_filter(|label| label == "main")
                .build(),
        )
        .plugin(tauri_plugin_store::Builder::new().build())
        .setup(move |app| {
            #[cfg(feature = "perf-harness")]
            perf_harness::start(app);

            note_media::stream::start(
                media_stream,
                media_index,
                media_store_source(app.handle().clone()),
            );

            // Start capturing home's shell env before anything can ask for a
            // worktree's: the ACP tools reconciler started below, doctor and
            // session starts all need it, and a cold `$SHELL -ils` takes
            // 10–25 s. It skips the capture queue, so the worktree captures
            // the first timelines start can't hold it up.
            shell_env::prewarm_home_env(session_runner::shell_env_cache());

            // Register the primary ACP bridge tools dir before any command
            // runs so binary resolution (session spawn, provider discovery)
            // prefers the managed bridge shims (or the STAGED_ACP_TOOLS_DIR
            // dev override) over user-installed copies. The shim dir path is
            // stable even before the first reconcile writes shims —
            // find_command probes per call and falls through to PATH until
            // then.
            if let Some(dir) = acp_tools::primary_tools_dir() {
                acp_client::set_bundled_tools_dir(dir);
            }

            // Install/upgrade the managed ACP bridges in the background at
            // launch and once a day thereafter; the renderer refreshes doctor +
            // provider discovery on each completion event.
            acp_tools_reconciler::spawn_reconcile_loop(app.handle());

            let updater_pubkey_present = app
                .config()
                .plugins
                .0
                .get("updater")
                .and_then(|value| value.as_object())
                .and_then(|updater| updater.get("pubkey"))
                .and_then(|pubkey| pubkey.as_str())
                .is_some_and(|pubkey| !pubkey.trim().is_empty());

            if updater_pubkey_present {
                app.handle()
                    .plugin(tauri_plugin_updater::Builder::new().build())?;
            }

            // Build a custom macOS application menu so that the app submenu,
            // "About" item, and "Quit" item use the capitalised product name
            // "Staged" instead of the lowercase Cargo package name "staged".
            #[cfg(target_os = "macos")]
            {
                use tauri::menu::{AboutMetadata, Menu, MenuItem, PredefinedMenuItem, Submenu};

                let handle = app.handle();
                let pkg_info = handle.package_info();
                let config = handle.config();
                let about_metadata = AboutMetadata {
                    name: Some("Staged".into()),
                    version: Some(pkg_info.version.to_string()),
                    copyright: config.bundle.copyright.clone(),
                    authors: config.bundle.publisher.clone().map(|p| vec![p]),
                    ..Default::default()
                };

                let settings_item = MenuItem::with_id(
                    handle,
                    "settings",
                    "Preferences…",
                    true,
                    Some("CmdOrCtrl+,"),
                )?;
                // ⇧⌘N, not plain ⌘N: the native accelerator consumes the
                // keydown before the webview sees it, and ⌘N belongs to the
                // frontend's New Project shortcut (`app-new-project`).
                let new_window_item = MenuItem::with_id(
                    handle,
                    "new_window",
                    "New Window",
                    true,
                    Some("CmdOrCtrl+Shift+N"),
                )?;
                let find_item =
                    MenuItem::with_id(handle, "find", "Find…", true, Some("CmdOrCtrl+F"))?;
                let find_next_item =
                    MenuItem::with_id(handle, "find_next", "Find Next", true, Some("CmdOrCtrl+G"))?;
                let find_previous_item = MenuItem::with_id(
                    handle,
                    "find_previous",
                    "Find Previous",
                    true,
                    Some("CmdOrCtrl+Shift+G"),
                )?;
                let delete_project_item = MenuItem::with_id(
                    handle,
                    "delete_project",
                    "Delete Project",
                    true,
                    Some("CmdOrCtrl+Backspace"),
                )?;
                let zoom_in_item =
                    MenuItem::with_id(handle, "zoom_in", "Zoom In", true, Some("CmdOrCtrl+="))?;
                let zoom_out_item =
                    MenuItem::with_id(handle, "zoom_out", "Zoom Out", true, Some("CmdOrCtrl+-"))?;
                let zoom_reset_item = MenuItem::with_id(
                    handle,
                    "zoom_reset",
                    "Actual Size",
                    true,
                    Some("CmdOrCtrl+0"),
                )?;
                // Custom rather than `PredefinedMenuItem::quit`: that one maps
                // straight to `NSApp terminate:`, which reaches no Tauri hook,
                // so Cmd+Q could never be gated on running sessions.
                let quit_item = MenuItem::with_id(
                    handle,
                    app_lifecycle::QUIT_MENU_ID,
                    "Quit Staged",
                    true,
                    Some("CmdOrCtrl+Q"),
                )?;
                // Recovery path for an app whose windows are all hidden: Cmd+Tab
                // sends no reopen event, so without this the app looks dead (the
                // same reason Slack exposes `Window ▸ Slack`).
                let show_window_item = MenuItem::with_id(
                    handle,
                    app_lifecycle::SHOW_WINDOW_MENU_ID,
                    "Staged",
                    true,
                    None::<&str>,
                )?;

                let app_menu = Submenu::with_items(
                    handle,
                    "Staged",
                    true,
                    &[
                        &PredefinedMenuItem::about(
                            handle,
                            Some("About Staged"),
                            Some(about_metadata),
                        )?,
                        &PredefinedMenuItem::separator(handle)?,
                        &settings_item,
                        &PredefinedMenuItem::separator(handle)?,
                        &PredefinedMenuItem::services(handle, None)?,
                        &PredefinedMenuItem::separator(handle)?,
                        &PredefinedMenuItem::hide(handle, None)?,
                        &PredefinedMenuItem::hide_others(handle, None)?,
                        &PredefinedMenuItem::separator(handle)?,
                        &quit_item,
                    ],
                )?;

                let file_menu = Submenu::with_items(
                    handle,
                    "File",
                    true,
                    &[
                        &new_window_item,
                        &PredefinedMenuItem::separator(handle)?,
                        &PredefinedMenuItem::close_window(handle, None)?,
                    ],
                )?;

                let edit_menu = Submenu::with_items(
                    handle,
                    "Edit",
                    true,
                    &[
                        &PredefinedMenuItem::undo(handle, None)?,
                        &PredefinedMenuItem::redo(handle, None)?,
                        &PredefinedMenuItem::separator(handle)?,
                        &PredefinedMenuItem::cut(handle, None)?,
                        &PredefinedMenuItem::copy(handle, None)?,
                        &PredefinedMenuItem::paste(handle, None)?,
                        &delete_project_item,
                        &PredefinedMenuItem::select_all(handle, None)?,
                        &PredefinedMenuItem::separator(handle)?,
                        &find_item,
                        &find_next_item,
                        &find_previous_item,
                    ],
                )?;

                let view_menu = Submenu::with_items(
                    handle,
                    "View",
                    true,
                    &[
                        &zoom_in_item,
                        &zoom_out_item,
                        &zoom_reset_item,
                        &PredefinedMenuItem::separator(handle)?,
                        &PredefinedMenuItem::fullscreen(handle, None)?,
                    ],
                )?;

                let window_menu = Submenu::with_id_and_items(
                    handle,
                    tauri::menu::WINDOW_SUBMENU_ID,
                    "Window",
                    true,
                    &[
                        &PredefinedMenuItem::minimize(handle, None)?,
                        &PredefinedMenuItem::maximize(handle, None)?,
                        &PredefinedMenuItem::separator(handle)?,
                        &PredefinedMenuItem::close_window(handle, None)?,
                        &PredefinedMenuItem::separator(handle)?,
                        &show_window_item,
                    ],
                )?;

                let menu = Menu::with_items(
                    handle,
                    &[&app_menu, &file_menu, &edit_menu, &view_menu, &window_menu],
                )?;

                app.set_menu(menu)?;
            }

            let data_dir = crate::paths::data_dir()
                .ok_or_else(|| "Cannot determine data directory".to_string())?;
            std::fs::create_dir_all(&data_dir)
                .map_err(|e| format!("Cannot create data dir: {e}"))?;

            let db_path = data_dir.join("data.db");

            // `legacy-worktrees-layout` must run synchronously before
            // `Store::new` — it's a filesystem rename that `Store` and
            // various `paths::*` lookups assume has already happened.
            crate::migrations::run_pending(&[crate::migrations::Migration {
                id: "legacy-worktrees-layout",
                run: crate::paths::migrate_legacy_worktrees_layout,
            }]);

            // Check compatibility *before* creating the store.
            let compat = store::check_db_compatibility(&db_path)
                .map_err(|e| format!("Cannot check database: {e}"))?;
            let session_registry = Arc::new(session_runner::SessionRegistry::new());
            // The branch queue's single entry point; every backend event that
            // can unblock a branch kicks through it. Managed before the store
            // so startup recovery below can kick.
            app.manage(Arc::new(session_queue::BranchQueueKicker::for_app(
                app.handle().clone(),
            )));
            // Store change feed: every mutating store method publishes a
            // StoreChange here; the coalescer forwards them to all windows
            // and web clients as domain events. Created unconditionally
            // (like the scheduler) so `confirm_reset_store` can wire the
            // same feed into a replacement store.
            let (store_change_tx, store_change_rx) =
                tokio::sync::broadcast::channel::<store::StoreChange>(1024);
            store_events::spawn(app.handle().clone(), store_change_rx);
            app.manage(store_change_tx.clone());
            // Session stream: session writes mark the hub's feed, and the hub
            // task sends each subscribed window or web client what it asked
            // for (see `session_stream.rs`). Created unconditionally, like
            // the change feed, so a replacement store gets the same feed.
            // The feed records nothing until a client subscribes.
            let session_stream = Arc::new(session_stream::SessionStreamHub::new(Arc::new(
                store::SessionFeed::default(),
            )));
            session_stream::spawn(app.handle().clone(), Arc::clone(&session_stream));
            // Backend-owned PR-poll scheduler. Managed unconditionally so the
            // interest/hint commands resolve even before the store exists (e.g.
            // during the needs-reset prompt); the tick loop is spawned once the
            // store is ready, either below or after a confirmed reset.
            let pr_scheduler = Arc::new(pr_poll_scheduler::PrPollScheduler::new());
            let rate_limit_scheduler = Arc::new(rate_limit_scheduler::RateLimitScheduler::new());
            let action_executor = Arc::new(actions::ActionExecutor::new());
            let action_registry = Arc::new(actions::ActionRegistry::new());

            let (store_slot, reset_info) = match compat {
                store::DbCompatibility::Ok => {
                    let s = open_store(
                        &db_path,
                        store_change_tx.clone(),
                        Arc::clone(session_stream.feed()),
                    )
                    .map_err(|e| format!("Failed to open store: {e}"))?;
                    let store_arc = Arc::new(s);
                    session_runner::recover_stale_queued_session_messages(&store_arc);
                    // Release action-detection windows whose owner process is
                    // dead — a hard kill mid-detection otherwise leaves the
                    // flag set forever, rejecting all later detection for that
                    // repo. Windows owned by other live instances stay put.
                    match actions::commands::recover_orphaned_detection_claims(
                        &store_arc,
                        session_runner::is_process_alive,
                    ) {
                        0 => {}
                        n => log::info!(
                            "Released {n} orphaned action-detection claim(s) from previous run(s)"
                        ),
                    }
                    // Clean up images left in "pending" state from compose
                    // dialogs that were abandoned (e.g. user quit mid-dialog).
                    match store_arc.cleanup_pending_images() {
                        Ok(0) => {}
                        Ok(n) => log::info!("Cleaned up {n} pending image(s) from previous run"),
                        Err(e) => log::warn!("Failed to clean up pending images: {e}"),
                    }
                    // Tool image housekeeping, on a thread of its own so it
                    // does not hold up launch. First remove the files nothing
                    // names any more: those a crash left between writing a
                    // file and its row, or between a delete and its cleanup.
                    // Then move the images of rows that settled before
                    // migration 0053 into files, from where the last launch
                    // got to (see `store/tool_image_backfill.rs`). In that
                    // order: the move writes files before the rows that name
                    // them. It logs its own progress.
                    {
                        let store = Arc::clone(&store_arc);
                        let housekeeping = std::thread::Builder::new()
                            .name("tool-image-housekeeping".to_string())
                            .spawn(move || {
                                match store.remove_unreferenced_tool_images() {
                                    Ok(0) => {}
                                    Ok(n) => log::info!("Removed {n} unused tool image file(s)"),
                                    Err(e) => {
                                        log::warn!("Failed to remove unused tool image files: {e}")
                                    }
                                }
                                if let Err(e) = store.backfill_tool_images() {
                                    log::warn!(
                                        "Stopped moving older tool images into files; the next \
                                         launch carries on: {e}"
                                    );
                                }
                            });
                        if let Err(e) = housekeeping {
                            log::warn!("Couldn't start the tool image housekeeping: {e}");
                        }
                    }
                    // Start the store-backed services only once the store is
                    // ready. The reset path calls the same helper after it
                    // creates a compatible replacement.
                    start_store_services(
                        Arc::clone(&store_arc),
                        Arc::clone(&pr_scheduler),
                        Arc::clone(&rate_limit_scheduler),
                        Arc::clone(&session_registry),
                        Arc::clone(&action_executor),
                        Arc::clone(&action_registry),
                        app.handle().clone(),
                    );
                    // `fsmonitor-v1` only flips `.git/config` flags on stale
                    // clones the user may not visit this session — per-project
                    // `ensure_local_clone` already re-applies the same config
                    // idempotently, so we can move the sweep off the startup
                    // critical path. A bare `std::thread` keeps it off the
                    // tokio worker pool (the sweep is fully sync) and dodges
                    // any uncertainty about runtime readiness during setup.
                    std::thread::spawn(|| {
                        crate::migrations::run_pending(&[crate::migrations::Migration {
                            id: "fsmonitor-v1",
                            run: crate::git::config_apply::migrate_existing_clones,
                        }]);
                    });
                    // Re-point de-duplicated PR branches whose upstream a
                    // bare `push -u` once clobbered, so they stop pushing to
                    // a stray remote branch. Needs git (and possibly `gh`),
                    // so it runs off the critical path; a repaired branch no
                    // longer qualifies, so there is no registry entry to keep.
                    std::thread::spawn({
                        let store = Arc::clone(&store_arc);
                        move || upstream_repair::run(&store)
                    });
                    (Mutex::new(Some(store_arc)), None)
                }
                store::DbCompatibility::NeedsReset { db_app_version } => {
                    let info = StoreIncompatibility {
                        db_app_version: db_app_version.clone(),
                        app_version: store::APP_VERSION.to_string(),
                        kind: "needs_reset".to_string(),
                    };
                    log::warn!(
                        "Database from v{} incompatible with v{}, will prompt user to reset",
                        db_app_version,
                        store::APP_VERSION,
                    );
                    (Mutex::new(None), Some(info))
                }
                store::DbCompatibility::TooNew { db_app_version } => {
                    let info = StoreIncompatibility {
                        db_app_version: db_app_version.clone(),
                        app_version: store::APP_VERSION.to_string(),
                        kind: "too_new".to_string(),
                    };
                    log::warn!(
                        "Database from v{} is newer than this build (v{}), user should update",
                        db_app_version,
                        store::APP_VERSION,
                    );
                    (Mutex::new(None), Some(info))
                }
            };

            app.manage(store_slot);
            app.manage(session_registry);
            app.manage(pr_scheduler);
            app.manage(session_stream);
            app.manage(window_commands::NewWindowState::new());
            app.manage(window_commands::UpdaterWindowState::default());
            app.manage(project_open::ProjectOpenState::default());
            app.manage(rate_limit_scheduler);
            app.manage(action_executor);
            app.manage(action_registry);
            app.manage(app_lifecycle::QuitState::default());
            app.manage(app_lifecycle::UsedWindows::default());
            app.manage(app_lifecycle::RevealedWindows::default());
            app.manage(launch_resume::LaunchResumeState::default());
            app.manage(DbState {
                db_path,
                needs_reset: Mutex::new(reset_info),
            });

            // Create the broadcast channel for web event streaming and manage it
            // so the web server and event emitters can access it.
            let (event_tx, _) = tokio::sync::broadcast::channel::<web_server::WebEvent>(256);
            app.manage(event_tx.clone());

            // The stagedctl credentials: the control server resolves bearers
            // against this registry and every local session start mints into
            // it, so it is managed ahead of `start` and of the recovery
            // below (pinned by a control_server test).
            app.manage(control_server::ControlGrants::default());

            // Control server for stagedctl — always on. Listens on a Unix
            // socket in the owner-private ~/.staged/control/<pid>/ directory
            // and exposes only the fixed allowlist in
            // `control_server::ALLOWED_COMMANDS`, to callers holding a
            // credential from the registry above. After the state above is
            // managed (its handlers dispatch against it) and before the
            // recovery below: the socket, discovery file and shim are ready
            // when `start` returns, and a session the recovery or the
            // startup kick starts keeps the env it launched with for life.
            control_server::start(app.handle().clone());

            // Startup queue recovery, once every piece of state a drain reads
            // is managed: the kicks below run drains on their own tasks, and
            // those resolve the store and registry from the handle.
            //
            // First the sessions whose owner process is dead (other live
            // Staged instances' sessions are left alone), then every branch
            // with queued rows — a queue left parked by a previous run, or by
            // a client that never got to its own startup drain, moves without
            // anyone connected.
            if let Ok(store) = get_store(&app.state::<Mutex<Option<Arc<Store>>>>()) {
                session_runner::recover_dead_sessions(Arc::clone(&store), app.handle().clone());
                // Recovery has left every orphaned Blox turn `disconnected`;
                // ask the workstations how each one ended.
                session_runner::reconcile::reconcile_all();
                // Then the sessions the last quit ended, offered to the main
                // window when it asks (see `launch_resume`). After the
                // dead-owner recovery, so crash-orphaned rows are in the set.
                launch_resume::detect_at_launch(app.handle(), &store);
                // Deferred pushes ("Push after current work") left armed by
                // the last run. After the offer is known, so a branch the
                // offer may put work back on waits for the answer.
                launch_resume::kick_deferred_pushes_at_launch(app.handle(), &store);
            }
            if let Some(path) = preferences_store_path_buf() {
                preference_events::forward_to_web(app.handle(), path, event_tx.clone());
            }
            // Transfers a previous run never finished, then old backups —
            // and only then the branch queues: a queue may hold rows that
            // waited for a transfer, which must not start on a branch whose
            // transfer is still being undone.
            let transfer_store = get_store(&app.state::<Mutex<Option<Arc<Store>>>>()).ok();
            let transfer_app = app.handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                if let Some(store) = &transfer_store {
                    let projects = project_transfer::recover_interrupted_transfers(store);
                    for project_id in &projects {
                        session_queue::flush_follow_ups_for_project(
                            &transfer_app,
                            store,
                            project_id,
                        );
                    }
                    session_queue::kick_all_with_queued_work(
                        &transfer_app,
                        store,
                        session_queue::KickSource::Startup,
                    );
                    // Remote branches a previous run left in `Starting`: the
                    // workstation may be up with nothing checked out in it.
                    // After the transfer recovery, whose branches are its own
                    // to provision.
                    workspace_setup::resume_pending_setups(&transfer_app, store);
                }
                project_transfer::prune_backups(transfer_store.as_deref());
            });

            // Web server startup is stubbed out in this build.
            // TODO(web): restore web server startup from the `mobile-web` branch.
            let web_server_enabled = std::env::var("STAGED_WEB_SERVER")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);

            if web_server_enabled {
                let auth_token = web_server::generate_token();
                web_server::start(web_server::WebAppState {
                    app_handle: app.handle().clone(),
                    event_tx,
                    auth_token,
                    sessions: std::sync::Arc::new(std::sync::Mutex::new(
                        std::collections::HashSet::new(),
                    )),
                });
            }

            app.handle().plugin(app_log::plugin())?;
            Ok(())
        })
        .on_menu_event(|app, event| {
            // Thin interpreter over `dispatch_menu_event`, which owns the
            // routing rules (and their tests).
            let focused = window_commands::focused_window(app);
            match dispatch_menu_event(event.id().as_ref(), focused.is_some()) {
                MenuDispatch::EmitToFocused(event_name) => {
                    // Some by construction: EmitToFocused is only returned when
                    // `focused.is_some()`.
                    if let Some(window) = focused {
                        if let Err(e) = app.emit_to(window.label(), event_name, ()) {
                            log::warn!("Failed to emit {event_name} event: {e}");
                        }
                    }
                }
                MenuDispatch::OpenWindowUnseeded => {
                    // Menus exist only on macOS, where menu events are delivered
                    // on the main thread — the same thread `setup` builds the
                    // first window on.
                    if let Err(e) = window_commands::open_new_window(app, None) {
                        log::warn!("Failed to open window from menu: {e}");
                    }
                }
                MenuDispatch::RequestQuit => {
                    app_lifecycle::request_quit(app, app_lifecycle::QuitTrigger::Explicit)
                }
                MenuDispatch::ShowWindow => app_lifecycle::show_a_window(app),
                MenuDispatch::Drop => {}
            }
        })
        .on_window_event(|window, event| {
            // Close-to-hide / the quit gate (`CloseRequested`).
            app_lifecycle::on_window_event(window, event);

            if let tauri::WindowEvent::Destroyed = event {
                // Native windows have no WS heartbeat and their PR-poll client
                // ids are exempt from TTL eviction, so a closed window must
                // explicitly drop its interest or the scheduler keeps polling
                // at that window's cadence forever.
                let app = window.app_handle();
                app.state::<Arc<pr_poll_scheduler::PrPollScheduler>>()
                    .disconnect_client(format!(
                        "{}{}",
                        pr_poll_scheduler::TAURI_CLIENT_PREFIX,
                        window.label()
                    ));
                // The window's session stream goes with it: its channel has
                // nowhere to deliver, and its interest would keep the
                // session feed recording for nobody.
                app.state::<Arc<session_stream::SessionStreamHub>>()
                    .disconnect(
                        &format!(
                            "{}{}",
                            pr_poll_scheduler::TAURI_CLIENT_PREFIX,
                            window.label()
                        ),
                        None,
                    );
                // Drop any unconsumed navigation seed (window closed pre-init).
                app.state::<window_commands::NewWindowState>()
                    .discard_seed(window.label());
                // The updater UI is window-owned but process-wide. A native
                // destruction hook is the reliable handoff point even when the
                // webview's frontend teardown never runs.
                if app
                    .state::<window_commands::UpdaterWindowState>()
                    .window_destroyed(window.label())
                {
                    if let Err(error) = app.emit("updater-owner-available", ()) {
                        log::warn!("Failed to announce updater ownership release: {error}");
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_store_status,
            confirm_reset_store,
            // Windows
            window_commands::new_window,
            window_commands::take_window_seed,
            window_commands::claim_updater_ownership,
            // Window reveal — desktop only; refused in web-mode `dispatch`,
            // where there is no native window to reveal.
            app_lifecycle::window_reveal::note_window_revealed,
            // Lifecycle — desktop only; the web-mode `dispatch` table refuses
            // this so a browser client can't quit the host.
            app_lifecycle::quit_app,
            // Launch resume — desktop only, main window only; refused in
            // web-mode `dispatch` so a browser client never triggers a
            // second resume of the same set.
            launch_resume::get_interrupted_sessions,
            launch_resume::resume_interrupted_sessions,
            list_projects,
            create_project,
            rename_project,
            list_project_repos,
            list_project_repos_by_project,
            list_recent_repos,
            get_suggested_repos,
            add_project_repo,
            update_project_repo_branch_name,
            clear_project_repo_reason,
            remove_project_repo,
            set_primary_project_repo,
            delete_project,
            // Tags
            tag_commands::get_tag_state,
            tag_commands::create_tag_group,
            tag_commands::rename_tag_group,
            tag_commands::set_icon_tag_group,
            tag_commands::set_tag_group_sidebar,
            tag_commands::reorder_tag_groups,
            tag_commands::delete_tag_group,
            tag_commands::create_tag,
            tag_commands::update_tag,
            tag_commands::move_tag,
            tag_commands::delete_tag,
            tag_commands::set_project_group_tag,
            tag_commands::set_project_tag_assigned,
            // Repo badges
            get_all_repo_badges,
            ensure_repo_badges,
            update_repo_badge,
            delete_repo_badge,
            // Pinned repos
            pin_repo,
            unpin_repo,
            reorder_pinned_repos,
            list_repos_for_home,
            set_repo_default_branch,
            detect_default_branch,
            get_repo_default_branch_timeline,
            clone_repo_locally,
            get_repo_clone_path,
            // GitHub
            github_commands::list_github_orgs,
            github_commands::list_github_repos,
            github_commands::list_user_repos,
            github_commands::get_github_repo,
            github_commands::search_github_repos,
            github_commands::check_monorepo_modules,
            github_commands::validate_subpath,
            github_commands::list_repo_directories,
            // Branches
            branches::get_branch,
            branches::list_branches_for_project,
            branches::list_branches_by_project,
            branches::create_branch,
            branches::setup_worktree,
            branches::setup_worktree_and_run_prerun,
            branches::setup_worktree_from_pr,
            branches::create_remote_branch,
            branches::start_workspace,
            branches::resume_workspace,
            branches::delete_branch,
            branches::rename_branch,
            branches::move_branch,
            project_transfer::commands::get_project_transfer_preflight,
            project_transfer::preflight_scan::start_project_transfer_preflight,
            project_transfer::preflight_scan::cancel_project_transfer_preflight,
            project_transfer::commands::transfer_project,
            project_transfer::commands::cancel_project_transfer,
            project_transfer::commands::list_transferring_projects,
            branches::get_blox_env,
            branches::get_workspace_info,
            branches::poll_workspace_status,
            branches::poll_all_workspace_statuses,
            // Actions
            list_project_actions,
            update_project_action,
            delete_project_action,
            list_action_contexts,
            list_repo_actions,
            list_all_repo_actions,
            create_repo_action,
            delete_all_repo_actions,
            delete_action_context,
            // Timeline
            timeline::get_branch_timeline,
            timeline::get_project_timeline,
            timeline::refresh_branch_git_state,
            timeline::list_parent_branch_commits,
            timeline::reset_branch_to_remote,
            // Notes
            note_commands::create_note,
            note_commands::update_note,
            note_commands::delete_note,
            note_commands::get_note,
            note_commands::get_note_previous_version,
            note_commands::set_note_read,
            note_commands::list_child_notes,
            note_commands::create_project_note,
            note_commands::list_project_notes,
            note_commands::get_project_note,
            note_commands::get_project_note_by_session,
            note_commands::get_branch_note_by_session,
            note_commands::set_project_note_read,
            note_commands::delete_project_note,
            // Project search
            project_search::get_project_search_index,
            // Project activity
            project_activity::get_project_activity,
            note_transfer::get_note_repo,
            note_transfer::move_note_to_project,
            note_transfer::copy_note_to_project,
            note_transfer::move_project_note_to_project,
            note_transfer::copy_project_note_to_project,
            // Images
            image_commands::create_image,
            image_commands::get_image_path,
            image_commands::get_image_data,
            image_commands::read_image_file,
            image_commands::delete_image,
            image_commands::list_branch_images,
            image_commands::create_image_from_data,
            image_commands::get_attachment_thumbnail,
            image_commands::get_media_dimensions,
            // Timeline delete commands
            timeline::get_worktree_changes_preview,
            timeline::discard_worktree_changes,
            timeline::delete_review,
            timeline::delete_commit,
            timeline::delete_pending_commit,
            // Git helpers
            github_commands::list_git_branches,
            github_commands::detect_default_branch_cmd,
            github_commands::prune_remote_refs,
            github_commands::check_existing_local_branch,
            github_commands::get_pr_for_repo,
            github_commands::get_pr_for_branch,
            github_commands::list_pull_requests,
            github_commands::get_parent_repo,
            github_commands::list_issues,
            github_commands::post_comment_to_github,
            // PRs
            prs::commands::create_pr,
            prs::commands::get_pr_url,
            prs::commands::update_branch_pr,
            prs::commands::refresh_pr_status,
            prs::commands::refresh_all_pr_statuses,
            prs::commands::has_unpushed_commits,
            prs::commands::push_branch,
            prs::commands::defer_branch_push,
            prs::commands::cancel_deferred_push,
            prs::commands::pull_or_queue_branch,
            prs::commands::rebase_branch,
            prs::commands::squash_commits,
            prs::commands::clear_branch_pr_status,
            pr_detection::recover_branch_pr,
            pr_detection::detect_branch_pr,
            pr_detection::link_branch_pr,
            // PR poll scheduler (frontend interest/hint layer)
            pr_poll_scheduler::set_foreground_project,
            pr_poll_scheduler::set_focus,
            pr_poll_scheduler::set_branch_pending,
            pr_poll_scheduler::refresh_now,
            pr_poll_scheduler::disconnect_client,
            // Session stream (pushed session updates)
            session_stream::commands::set_session_stream_interest,
            session_stream::commands::check_session_stream,
            // Utilities
            util_commands::open_url,
            util_commands::is_sq_available,
            util_commands::read_text_file,
            util_commands::resolve_path_aliases,
            util_commands::preferences_store_path,
            util_commands::check_blox_auth,
            util_commands::get_available_openers,
            util_commands::open_in_app,
            // Sessions
            session_commands::discover_acp_providers,
            session_commands::discover_acp_config,
            session_commands::get_active_sessions,
            session_commands::list_child_sessions,
            session_commands::get_session,
            session_commands::get_session_messages,
            session_commands::get_session_acp_metadata_messages,
            session_commands::get_session_acp_metadata_messages_since,
            session_commands::poll_session,
            session_commands::get_session_acp_initialization,
            session_commands::get_tool_image,
            session_commands::get_tool_call_body,
            session_commands::count_assistant_messages_after,
            session_commands::mark_session_chat_read,
            session_commands::start_session,
            session_commands::resume_session,
            session_commands::queue_session_message,
            session_commands::list_queued_session_messages,
            session_commands::delete_queued_session_message,
            session_commands::send_queued_session_message,
            session_commands::send_session_message_now,
            session_commands::get_session_live_delivery,
            session_commands::build_note_followup_message,
            session_commands::cancel_session,
            session_commands::stop_session_async_task,
            session_commands::get_session_background_hold,
            session_runner::reconcile::reconcile_session,
            session_runner::reconcile::get_session_reconcile_states,
            workspace_setup::failures::get_workspace_setup_errors,
            session_commands::delete_session,
            session_commands::start_branch_session,
            session_commands::start_or_queue_branch_session,
            session_commands::queue_branch_session,
            session_commands::start_queued_session_now,
            session_commands::start_project_session,
            // Actions
            actions::commands::detect_repo_actions,
            actions::commands::run_branch_action,
            actions::commands::run_repo_action,
            actions::commands::stop_branch_action,
            actions::commands::get_running_branch_actions,
            actions::commands::get_all_running_actions,
            actions::commands::get_action_output_buffer,
            actions::commands::clear_action_execution,
            actions::commands::run_prerun_actions,
            actions::commands::get_run_phase,
            actions::commands::update_run_detection_mode,
            // Diff
            diff_commands::get_diff_files,
            diff_commands::get_file_diff,
            diff_commands::get_file_at_ref,
            // Review
            review_commands::ensure_review,
            review_commands::find_review,
            review_commands::get_review,
            review_commands::mark_reviewed,
            review_commands::unmark_reviewed,
            review_commands::add_comment,
            review_commands::update_comment,
            review_commands::link_comment_session,
            review_commands::get_branch_commit_by_session,
            review_commands::delete_comment,
            review_commands::delete_all_comments,
            review_commands::restore_comment,
            review_commands::get_deleted_comments,
            review_commands::add_reference_file,
            review_commands::remove_reference_file,
            // Doctor
            doctor::run_doctor,
            doctor::run_doctor_freshness,
            doctor::run_doctor_fix,
            doctor::login::start_doctor_login,
            doctor::login::cancel_doctor_login,
            doctor::login::doctor_login_status,
            doctor::login::send_doctor_login_code,
            doctor::run_doctor_update,
            // stagedctl connected apps (consent + Settings)
            control_server::commands::list_pending_control_authorizations,
            control_server::commands::answer_control_authorization,
            control_server::commands::list_control_grants,
            control_server::commands::revoke_control_grant,
            // stagedctl project open (the window's side of a request)
            project_open::commands::list_pending_project_opens,
            project_open::commands::answer_project_open,
            // stagedctl on PATH (Settings action)
            stagedctl_link::commands::link_stagedctl_on_path,
        ])
        .build(context)
        .expect("error while building tauri application")
        .run(|app_handle, event| match event {
            // Now that window close is intercepted, the only producers are our
            // own confirmed quit (which has already cleaned up) and the updater's
            // relaunch — which ignores `prevent_exit` anyway, so nothing here
            // tries to hold the exit back.
            tauri::RunEvent::ExitRequested { .. } => {
                app_lifecycle::shutdown_cleanup(app_handle);
            }
            // The only hook on the `NSApp terminate:` path (Dock ▸ Quit, logout),
            // which never emits `ExitRequested`. Without it those quits orphan
            // the agent and action child processes.
            tauri::RunEvent::Exit => {
                app_lifecycle::shutdown_cleanup(app_handle);
            }
            // Dock-icon click or `open -a Staged` on an app whose windows are
            // all hidden.
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } => {
                app_lifecycle::show_a_window(app_handle);
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::{
        dispatch_menu_event, open_store, pin_repo_impl, read_legacy_preferences, reset_store,
        DbState, MenuDispatch, StoreIncompatibility,
    };
    use crate::store::{LegacyImportOutcome, LegacyStatusOptions};
    use std::sync::{Arc, Barrier, Mutex};

    fn reset_info(kind: &str) -> StoreIncompatibility {
        StoreIncompatibility {
            db_app_version: "0.1.0".to_string(),
            app_version: "0.2.0".to_string(),
            kind: kind.to_string(),
        }
    }

    #[test]
    fn concurrent_store_resets_create_the_replacement_once() {
        let dir = tempfile::tempdir().unwrap();
        let db_state = Arc::new(DbState {
            db_path: dir.path().join("data.db"),
            needs_reset: Mutex::new(Some(reset_info("needs_reset"))),
        });
        let store_slot = Arc::new(Mutex::new(None));
        let (store_change_tx, _) = tokio::sync::broadcast::channel(4);
        let barrier = Arc::new(Barrier::new(3));

        let handles: Vec<_> = (0..2)
            .map(|_| {
                let db_state = Arc::clone(&db_state);
                let store_slot = Arc::clone(&store_slot);
                let store_change_tx = store_change_tx.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    reset_store(&db_state, &store_slot, &store_change_tx, &Arc::default())
                        .unwrap()
                        .is_some()
                })
            })
            .collect();

        barrier.wait();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();

        assert_eq!(results.iter().filter(|performed| **performed).count(), 1);
        assert!(store_slot.lock().unwrap().is_some());
        assert!(db_state.needs_reset.lock().unwrap().is_none());
        assert!(db_state.db_path.exists());
    }

    #[test]
    fn legacy_preferences_are_none_only_when_the_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");

        assert_eq!(read_legacy_preferences(&path), Ok(None));

        std::fs::write(&path, "{\"project-status-options\": [").unwrap();
        let error = read_legacy_preferences(&path).unwrap_err();
        assert!(error.contains("parsing"), "{error}");

        std::fs::write(&path, "{\"project-status-options\": []}").unwrap();
        let prefs = read_legacy_preferences(&path).unwrap().unwrap();
        assert_eq!(prefs["project-status-options"], serde_json::json!([]));

        // A directory where the file should be is an error, not "missing".
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(read_legacy_preferences(&path).is_err());
    }

    #[test]
    fn open_store_imports_the_defaults_when_there_are_no_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _) = tokio::sync::broadcast::channel(4);

        let store = open_store(&dir.path().join("data.db"), tx, Arc::default()).unwrap();

        // The marker is gone, so a second import is a no-op...
        assert_eq!(
            store
                .import_legacy_project_statuses(&LegacyStatusOptions::Defaults)
                .unwrap(),
            LegacyImportOutcome::AlreadyImported
        );
        // ...and the Status group holds the seven defaults.
        let state = store.get_tag_state().unwrap();
        assert_eq!(state.groups.len(), 1);
        assert_eq!(state.tags.len(), 7);
    }

    #[test]
    fn open_store_holds_the_import_while_preferences_are_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("data.db");
        let prefs_path = dir.path().join("preferences.json");
        let (tx, _) = tokio::sync::broadcast::channel(4);

        // A half-written file: another instance may be saving it right now.
        std::fs::write(&prefs_path, "{\"project-status-options\": [{\"id\": \"cu").unwrap();
        let store = open_store(&db_path, tx.clone(), Arc::default()).unwrap();

        // Nothing was imported and the marker is still there.
        assert!(store.get_tag_state().unwrap().groups.is_empty());
        drop(store);

        // Next launch, the file is whole: the user's custom list is imported.
        std::fs::write(
            &prefs_path,
            "{\"project-status-options\": [{\"id\": \"custom\", \"label\": \"Custom\"}]}",
        )
        .unwrap();
        let store = open_store(&db_path, tx, Arc::default()).unwrap();

        let state = store.get_tag_state().unwrap();
        assert_eq!(state.groups.len(), 1);
        assert_eq!(
            state.tags.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["custom"]
        );
        assert_eq!(
            store
                .import_legacy_project_statuses(&LegacyStatusOptions::Defaults)
                .unwrap(),
            LegacyImportOutcome::AlreadyImported
        );
    }

    #[test]
    fn a_too_new_store_cannot_be_reset_by_invoking_the_command_directly() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("data.db");
        std::fs::write(&db_path, b"newer database").unwrap();
        let db_state = DbState {
            db_path: db_path.clone(),
            needs_reset: Mutex::new(Some(reset_info("too_new"))),
        };
        let store_slot = Mutex::new(None);
        let (store_change_tx, _) = tokio::sync::broadcast::channel(4);

        let error = match reset_store(&db_state, &store_slot, &store_change_tx, &Arc::default()) {
            Err(error) => error,
            Ok(_) => panic!("too-new store should not be reset"),
        };

        assert!(error.contains("newer Staged version"));
        assert_eq!(std::fs::read(db_path).unwrap(), b"newer database");
        assert!(store_slot.lock().unwrap().is_none());
        assert_eq!(
            db_state
                .needs_reset
                .lock()
                .unwrap()
                .as_ref()
                .map(|info| info.kind.as_str()),
            Some("too_new")
        );
    }

    /// Every menu item this app defines, with the frontend event it routes to.
    const MENU_ITEMS: &[(&str, &str)] = &[
        ("new_window", "menu:new-window"),
        ("settings", "menu:settings"),
        ("find", "menu:find"),
        ("find_next", "menu:find-next"),
        ("find_previous", "menu:find-previous"),
        ("delete_project", "menu:delete-project"),
        ("zoom_in", "menu:zoom-in"),
        ("zoom_out", "menu:zoom-out"),
        ("zoom_reset", "menu:zoom-reset"),
    ];

    #[test]
    fn menu_events_go_to_the_focused_window() {
        for (id, event_name) in MENU_ITEMS {
            assert_eq!(
                dispatch_menu_event(id, true),
                MenuDispatch::EmitToFocused(event_name),
                "menu item {id} should emit {event_name} to the focused window"
            );
        }
    }

    #[test]
    fn new_window_falls_back_to_native_creation_with_no_focused_window() {
        assert_eq!(
            dispatch_menu_event("new_window", false),
            MenuDispatch::OpenWindowUnseeded
        );
    }

    #[test]
    fn other_menu_events_drop_with_no_focused_window() {
        for (id, _) in MENU_ITEMS.iter().filter(|(id, _)| *id != "new_window") {
            assert_eq!(
                dispatch_menu_event(id, false),
                MenuDispatch::Drop,
                "window-scoped menu item {id} has no target and should drop"
            );
        }
    }

    #[test]
    fn unknown_menu_events_drop_regardless_of_focus() {
        for id in ["", "menu:new-window", "New Window"] {
            assert_eq!(dispatch_menu_event(id, true), MenuDispatch::Drop);
            assert_eq!(dispatch_menu_event(id, false), MenuDispatch::Drop);
        }
    }

    /// The lifecycle items must route with no window focused: every window
    /// being hidden is exactly when `Window ▸ Staged` and a gateable `Cmd+Q`
    /// matter most.
    #[test]
    fn lifecycle_menu_events_route_to_the_backend_regardless_of_focus() {
        for focused in [true, false] {
            assert_eq!(
                dispatch_menu_event(crate::app_lifecycle::QUIT_MENU_ID, focused),
                MenuDispatch::RequestQuit
            );
            assert_eq!(
                dispatch_menu_event(crate::app_lifecycle::SHOW_WINDOW_MENU_ID, focused),
                MenuDispatch::ShowWindow
            );
        }
    }

    fn store_with_badge(default_branch: Option<&str>) -> Arc<crate::store::Store> {
        let store = Arc::new(crate::store::Store::in_memory().unwrap());
        store
            .create_repo_badge(&crate::store::RepoBadge {
                github_repo: "acme/widgets".to_string(),
                subpath: String::new(),
                short_name: "wid".to_string(),
                hue: 120.0,
                created_at: crate::store::now_timestamp(),
                pinned: false,
                pin_sort_order: None,
                default_branch: None,
            })
            .unwrap();
        if let Some(branch) = default_branch {
            store
                .set_default_branch("acme/widgets", "", branch)
                .unwrap();
        }
        store
    }

    /// The badge already knows its default branch, so the backfill has
    /// nothing to ask git or `gh` for and the test spawns no process.
    #[test]
    fn pin_repo_impl_pins_a_badge_and_keeps_its_default_branch() {
        let store = store_with_badge(Some("trunk"));

        pin_repo_impl(&store, "acme/widgets", "").unwrap();

        let badge = store.get_repo_badge("acme/widgets", "").unwrap().unwrap();
        assert!(badge.pinned);
        assert_eq!(badge.pin_sort_order, Some(0));
        assert_eq!(badge.default_branch.as_deref(), Some("trunk"));
    }

    /// The pin write fails first, so no backfill is attempted for a repo
    /// that has no badge.
    #[test]
    fn pin_repo_impl_reports_a_missing_badge() {
        let store = store_with_badge(Some("trunk"));

        let error = pin_repo_impl(&store, "acme/unknown", "").unwrap_err();

        assert!(error.contains("No badge found"), "{error}");
    }
}
