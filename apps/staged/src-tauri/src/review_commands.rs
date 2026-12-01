//! Review commands — code review CRUD operations.

use crate::git;
use crate::store::Store;
use std::sync::{Arc, Mutex};

/// Run a command's store work on the blocking pool. Inline, an `async fn`
/// command runs on a runtime worker, and a wait for the store there holds up
/// the timers and sockets every other task depends on. Only the store handle
/// lookup runs inline.
async fn on_store<T, F>(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&Store) -> Result<T, crate::store::StoreError> + Send + 'static,
{
    let store = crate::get_store(&store)?;
    crate::store::store_blocking(move || work(&store).map_err(|e| e.to_string()))
        .await
        .map_err(|e| format!("review store task failed: {e}"))?
}

/// Get or create a review for a branch + commit + scope.
///
/// This is the "lazy create" entry point — called when the user does
/// their first persistent action (comment, mark reviewed, etc.).
/// If a review already exists for this triple, returns it.
#[tauri::command(rename_all = "camelCase")]
pub async fn ensure_review(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
    commit_sha: String,
    scope: String,
) -> Result<crate::store::Review, String> {
    let store = crate::get_store(&store)?;
    crate::store::store_blocking(move || {
        let review_scope = crate::store::ReviewScope::parse(&scope)
            .ok_or_else(|| format!("Invalid scope: {scope}"))?;
        store
            .ensure_review(&branch_id, &commit_sha, review_scope)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("ensure_review task failed: {e}"))?
}

/// Find an existing review by (branch, commit, scope) without creating one.
#[tauri::command(rename_all = "camelCase")]
pub async fn find_review(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
    commit_sha: String,
    scope: String,
) -> Result<Option<crate::store::Review>, String> {
    let store = crate::get_store(&store)?;
    crate::store::store_blocking(move || {
        let review_scope = crate::store::ReviewScope::parse(&scope)
            .ok_or_else(|| format!("Invalid scope: {scope}"))?;
        store
            .find_review(&branch_id, &commit_sha, review_scope)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("find_review task failed: {e}"))?
}

/// Get a review by ID with all child data.
#[tauri::command(rename_all = "camelCase")]
pub async fn get_review(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    review_id: String,
) -> Result<Option<crate::store::Review>, String> {
    on_store(store, move |store| store.get_review(&review_id)).await
}

/// Mark a file as reviewed.
#[tauri::command(rename_all = "camelCase")]
pub async fn mark_reviewed(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    review_id: String,
    path: String,
) -> Result<(), String> {
    on_store(store, move |store| store.mark_reviewed(&review_id, &path)).await
}

/// Unmark a file as reviewed.
#[tauri::command(rename_all = "camelCase")]
pub async fn unmark_reviewed(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    review_id: String,
    path: String,
) -> Result<(), String> {
    on_store(store, move |store| store.unmark_reviewed(&review_id, &path)).await
}

/// Add a comment to a review.
#[tauri::command(rename_all = "camelCase")]
pub async fn add_comment(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    review_id: String,
    path: String,
    span_start: u32,
    span_end: u32,
    content: String,
) -> Result<crate::store::Comment, String> {
    on_store(store, move |store| {
        let comment =
            crate::store::Comment::new(&path, git::Span::new(span_start, span_end), &content);
        store.add_comment(&review_id, &comment)?;
        Ok(comment)
    })
    .await
}

/// Update a comment's content.
#[tauri::command(rename_all = "camelCase")]
pub async fn update_comment(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    comment_id: String,
    content: String,
) -> Result<(), String> {
    on_store(store, move |store| {
        store.update_comment(&comment_id, &content)
    })
    .await
}

/// Link a comment to the note/commit session started from its button.
///
/// `session_type` is `"note"` or `"commit"`; the two links are independent so
/// a single comment can have both. Called after a session successfully starts
/// from a review comment so the button can reflect that session's state.
#[tauri::command(rename_all = "camelCase")]
pub async fn link_comment_session(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    comment_id: String,
    session_id: String,
    session_type: String,
) -> Result<(), String> {
    on_store(store, move |store| {
        store.set_comment_session(&comment_id, &session_type, &session_id)
    })
    .await
}

/// Resolve the commit SHA produced by a session.
///
/// Returns `None` when no commit is linked to the session or when its SHA has
/// not landed yet (pending commit). Lets the frontend show a comment's
/// completed commit in the open diff viewer without refetching the whole
/// branch timeline.
#[tauri::command(rename_all = "camelCase")]
pub async fn get_branch_commit_by_session(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    session_id: String,
) -> Result<Option<String>, String> {
    on_store(store, move |store| {
        let commit = store.get_commit_by_session(&session_id)?;
        Ok(commit.and_then(|c| c.sha))
    })
    .await
}

/// Delete a comment.
#[tauri::command(rename_all = "camelCase")]
pub async fn delete_comment(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    comment_id: String,
) -> Result<(), String> {
    on_store(store, move |store| store.delete_comment(&comment_id)).await
}

/// Soft-delete all active comments for a review in one atomic operation.
#[tauri::command(rename_all = "camelCase")]
pub async fn delete_all_comments(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    review_id: String,
) -> Result<(), String> {
    on_store(store, move |store| store.delete_all_comments(&review_id)).await
}

/// Restore a soft-deleted comment.
#[tauri::command(rename_all = "camelCase")]
pub async fn restore_comment(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    comment_id: String,
) -> Result<(), String> {
    on_store(store, move |store| store.restore_comment(&comment_id)).await
}

/// Get soft-deleted comments for a review.
#[tauri::command(rename_all = "camelCase")]
pub async fn get_deleted_comments(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    review_id: String,
) -> Result<Vec<crate::store::Comment>, String> {
    on_store(store, move |store| store.get_deleted_comments(&review_id)).await
}

/// Add a reference file to a review.
#[tauri::command(rename_all = "camelCase")]
pub async fn add_reference_file(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    review_id: String,
    path: String,
) -> Result<(), String> {
    on_store(store, move |store| {
        store.add_reference_file(&review_id, &path)
    })
    .await
}

/// Remove a reference file from a review.
#[tauri::command(rename_all = "camelCase")]
pub async fn remove_reference_file(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    review_id: String,
    path: String,
) -> Result<(), String> {
    on_store(store, move |store| {
        store.remove_reference_file(&review_id, &path)
    })
    .await
}
