//! Background setup for a branch that was just written for a project's repo.

use std::sync::Arc;

use tauri::Manager;

use crate::branches;
use crate::store::Store;

/// Background worktree + prerun-actions setup for the branch a repo was just
/// attached to a project with, or a branch just added to an attached repo —
/// fire and forget. Shared by project creation, the `add_project_repo`
/// command, the note move that adds a repo on the way and the
/// `add_project_branch` command, through
/// [`super::create_project_and_setup`], [`super::add_project_repo_and_setup`]
/// and [`super::add_project_branch_and_setup`].
///
/// The branch is named by its id, which the caller has from the row it just
/// wrote. A repo can hold several branches, so the repo alone does not say
/// which of them is new.
///
/// What it does depends on the branch:
///
/// - **Local**: creates the git worktree, then runs the repo's prerun
///   actions.
/// - **Remote, `provisions_workspace`**: nothing. No workspace is running to
///   clone into; the frontend's workspace lifecycle runs `start_workspace`
///   for the `Starting` branch, which starts the workspace from this repo.
/// - **Remote, joining a running workspace**: clones the repo into it.
///
/// `provisions_workspace` is whether the branch provisions the project's
/// Blox workspace: [`super::add_repo::AddedProjectRepo`]'s field for an
/// added repo, always the case for the remote branch a project is created
/// with, and never for a branch added to an attached repo, which is local. `log_tag` names the entry point in the log lines.
pub(super) fn spawn_project_repo_setup(
    app_handle: tauri::AppHandle,
    store: Arc<Store>,
    project_id: String,
    branch_id: String,
    provisions_workspace: bool,
    log_tag: &'static str,
) {
    log::info!(
        "[{log_tag}] spawning background setup for branch {branch_id} in project {project_id}"
    );
    tauri::async_runtime::spawn(async move {
        crate::web_server::emit_to_all(&app_handle, "project-setup-progress", project_id.clone());

        // This task runs on a runtime worker: the read goes to the blocking
        // pool, in the foreground lane, as the user is waiting on the setup.
        let read = {
            let store = Arc::clone(&store);
            let branch_id = branch_id.clone();
            crate::store::store_blocking(move || branch_to_set_up(&store, &branch_id)).await
        };
        let branch = match read {
            Ok(Ok(Some(branch))) => branch,
            Ok(Ok(None)) => {
                log::warn!("[{log_tag}] branch {branch_id} is gone; nothing to set up");
                return;
            }
            Ok(Err(e)) => {
                log::warn!("[{log_tag}] failed to read branch {branch_id}: {e}");
                return;
            }
            Err(e) => {
                log::warn!("[{log_tag}] reading branch {branch_id} did not finish: {e}");
                return;
            }
        };

        if branch.workspace_name.is_none() {
            // Local branch: set up git worktree and run prerun actions.
            let branch_id = branch.id.clone();
            let store_clone = Arc::clone(&store);
            let app_handle_clone = app_handle.clone();
            let worktree_result = tauri::async_runtime::spawn_blocking(move || {
                branches::setup_worktree_sync(&store_clone, &branch_id, &app_handle_clone)
            })
            .await;

            match worktree_result {
                Ok(Ok(path)) => {
                    log::info!("[{log_tag}] worktree ready at {path}");
                    crate::web_server::emit_to_all(
                        &app_handle,
                        "project-setup-progress",
                        project_id.clone(),
                    );
                }
                Ok(Err(e)) => {
                    log::warn!("[{log_tag}] worktree setup failed: {e}");
                    return;
                }
                Err(e) => {
                    log::warn!("[{log_tag}] worktree task panicked: {e}");
                    return;
                }
            }

            let executor = app_handle.state::<Arc<crate::actions::ActionExecutor>>();
            let act_registry = app_handle.state::<Arc<crate::actions::ActionRegistry>>();
            if let branches::PrerunOutcome::Ran(_) = branches::claim_and_run_prerun_actions(
                &store,
                &app_handle,
                &branch.id,
                &executor,
                &act_registry,
                None,
                log_tag,
            )
            .await
            {
                crate::web_server::emit_to_all(
                    &app_handle,
                    "project-setup-progress",
                    project_id.clone(),
                );
            }
        } else if provisions_workspace {
            // Nothing is running to clone into yet. As with a project created
            // with a repo, the workspace lifecycle runs `start_workspace` for
            // the `Starting` branch, which starts the workspace from this repo.
            log::info!(
                "[{log_tag}] branch '{}' provisions workspace '{}'; leaving the clone to start_workspace",
                branch.branch_name,
                branch.workspace_name.as_deref().unwrap_or_default()
            );
        } else {
            // Remote branch: clone the repo into the running workspace,
            // fetch the base branch, and create the feature branch.
            match branches::setup_remote_repo_clone(&store, &app_handle, &branch.id).await {
                Ok(()) => {
                    log::info!(
                        "[{log_tag}] remote repo cloned for branch '{}'",
                        branch.branch_name
                    );
                }
                Err(e) => {
                    log::warn!(
                        "[{log_tag}] remote repo clone failed for branch '{}': {e}",
                        branch.branch_name
                    );
                    crate::web_server::emit_to_all(
                        &app_handle,
                        "project-setup-progress",
                        project_id,
                    );
                    return;
                }
            }
            crate::web_server::emit_to_all(&app_handle, "project-setup-progress", project_id);
        }
    });
}

/// The branch a setup was started for, read by its id. `None` when the branch
/// was deleted between the write and the setup.
///
/// The setup used to take the first branch of the repo, which is the new one
/// only while a repo holds a single branch.
fn branch_to_set_up(
    store: &Store,
    branch_id: &str,
) -> Result<Option<crate::store::Branch>, crate::store::StoreError> {
    store.get_branch(branch_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    /// A repo row with two branches: the setup started for the second one
    /// reads the second one, not the row's oldest branch.
    #[test]
    fn the_setup_reads_the_branch_it_was_started_for_when_the_repo_has_two() {
        let store = Store::in_memory().unwrap();
        let project = store::Project::named("Two branches");
        store.create_project(&project).unwrap();
        let repo = store::ProjectRepo::new(&project.id, "acme/widgets", None);
        store.create_project_repo(&repo, "feature-a").unwrap();
        let mut older =
            store::Branch::new(&project.id, "feature-a", "origin/main").with_project_repo(&repo.id);
        older.created_at = 1_000;
        store.create_branch(&older).unwrap();
        let mut newer =
            store::Branch::new(&project.id, "feature-b", "origin/main").with_project_repo(&repo.id);
        newer.created_at = 2_000;
        store.create_branch(&newer).unwrap();
        // The row's first branch is the older one, which is what the setup
        // used to take whichever branch it was started for.
        let listed = store.list_branches_for_project(&project.id).unwrap();
        assert_eq!(listed[0].id, older.id);

        let read = |id: &str| branch_to_set_up(&store, id).unwrap();
        let for_newer = read(&newer.id).expect("the newer branch");
        assert_eq!(for_newer.id, newer.id);
        assert_eq!(for_newer.branch_name, "feature-b");
        assert_eq!(read(&older.id).expect("the older branch").id, older.id);

        // A branch deleted before its setup ran is nothing to set up, and
        // does not fall back to a sibling.
        store.delete_branch(&newer.id).unwrap();
        assert!(read(&newer.id).is_none());
    }
}
