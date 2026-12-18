//! Setting up the branch a tool call has just written, before the call
//! replies.
//!
//! `add_project_repo` and `add_repo_branch` both write a branch row and
//! then need its worktree. The app's own commands leave that to a
//! background task. The tools wait for the worktree instead, so their reply
//! can say whether a session can start on the branch: the next thing the
//! agent does is usually `start_repo_session`, which refuses a branch with
//! no worktree.

use std::sync::Arc;

use super::ProjectToolsHandler;
use crate::store::Branch;

/// What became of the setup of a branch a tool just added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BranchSetup {
    /// A local branch whose worktree is on disk. `runs_setup_actions` is
    /// whether the handler has the action executor and registry the
    /// detached setup task needs; without them that task logs and skips,
    /// so a reply must not claim setup actions are in flight.
    WorktreeReady { runs_setup_actions: bool },
    /// A local branch whose worktree could not be made, with the cause as
    /// the reply words it. The branch row stays.
    WorktreeFailed(String),
    /// A branch in a remote workspace: nothing is set up here.
    Remote,
}

impl ProjectToolsHandler {
    /// Tell the app the project has a new branch, make a local branch's
    /// worktree, and start its setup actions in the background.
    ///
    /// `tool` names the calling tool in the log lines.
    pub(super) async fn set_up_added_branch(
        &self,
        branch: &Branch,
        tool: &'static str,
    ) -> BranchSetup {
        // Notify the UI so the branch appears immediately.
        crate::web_server::emit_to_all(
            &self.app_handle,
            "project-setup-progress",
            self.project_id.clone(),
        );

        if branch.workspace_name.is_some() {
            return BranchSetup::Remote;
        }

        log::debug!(
            "[project_mcp] {tool}: setting up worktree for branch {}",
            branch.branch_name
        );
        let branch_id = branch.id.clone();
        let store = Arc::clone(&self.store);
        let app_handle = self.app_handle.clone();
        let worktree_result = tauri::async_runtime::spawn_blocking(move || {
            // Reuse the core logic from branches::setup_worktree, run to
            // its end here.
            crate::branches::setup_worktree_sync(&store, &branch_id, &app_handle)
        })
        .await;

        match worktree_result {
            Ok(Ok(path)) => {
                log::debug!("[project_mcp] {tool}: worktree ready at {path}");
                // Notify UI that the worktree is ready so branch state updates
                crate::web_server::emit_to_all(
                    &self.app_handle,
                    "project-setup-progress",
                    self.project_id.clone(),
                );
            }
            Ok(Err(e)) => {
                log::warn!("[project_mcp] {tool}: worktree setup failed (continuing): {e}");
                // Don't abort — the row is written, and the reply says what
                // became of its worktree.
                return BranchSetup::WorktreeFailed(format!("worktree setup failed: {e}"));
            }
            Err(e) => {
                log::warn!("[project_mcp] {tool}: worktree task panicked (continuing): {e}");
                return BranchSetup::WorktreeFailed(format!("worktree task error: {e}"));
            }
        }

        // Prerun waits out any in-flight action detection and then runs
        // each setup action to completion — minutes, against an MCP
        // client's request timeout. Nothing in the reply derives from it,
        // so the whole tail is detached. Structurally this is the Tauri
        // commands' spawned setup task.
        let store = Arc::clone(&self.store);
        let app_handle = self.app_handle.clone();
        let project_id = self.project_id.clone();
        let branch_id = branch.id.clone();
        let executor = self.action_executor.clone();
        let act_registry = self.action_registry.clone();
        tauri::async_runtime::spawn(async move {
            // Run detect_actions + prerun actions if we have an executor
            if let (Some(executor), Some(act_registry)) = (executor, act_registry) {
                if let crate::branches::PrerunOutcome::Ran(_) =
                    crate::branches::claim_and_run_prerun_actions(
                        &store,
                        &app_handle,
                        &branch_id,
                        &executor,
                        &act_registry,
                        None,
                        &format!("project_mcp {tool}"),
                    )
                    .await
                {
                    // Notify UI that prerun actions finished
                    crate::web_server::emit_to_all(
                        &app_handle,
                        "project-setup-progress",
                        project_id,
                    );
                }
            } else {
                log::debug!(
                    "[project_mcp] {tool}: no action executor available, skipping prerun actions"
                );
            }
        });

        // The reply is the agent's whole account of what just happened, so
        // it only promises setup actions when the task above can actually
        // run them. Whether the executor is there is known right here,
        // synchronously — the task's other way out (losing the one-shot
        // setup claim) isn't, but the branch was created moments ago by
        // this call, so nothing else has had it to claim.
        BranchSetup::WorktreeReady {
            runs_setup_actions: self.action_executor.is_some() && self.action_registry.is_some(),
        }
    }
}
