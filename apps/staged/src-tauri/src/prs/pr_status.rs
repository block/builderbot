//! GitHub pull-request status for a branch: fetching it (one branch, or a
//! project's branches through a bounded pool), caching it on the branch row,
//! announcing it to every client, and clearing it when a push makes it stale.
//!
//! The fetch also says which branch the pull request targets. While the pull
//! request is open that is the branch's base, whatever Staged stored when the
//! branch was made: GitHub retargets a pull request when the branch under it
//! is merged and deleted, and anyone can retarget one by hand. So recording
//! a status also moves the stored base to GitHub's when they differ
//! ([`base_to_follow`]), and says so with `branch-base-changed`.
//!
//! A pull request that has just been merged is also when GitHub retargets
//! the pull requests stacked on it, if its branch was deleted with the
//! merge. Those were fetched in the same round, before or after the merge.
//! So the first status that says `MERGED` asks the poll for one more round
//! of the project, when the project has a branch stacked on the merged one
//! with a pull request of its own ([`stacked_pull_requests`]).

use serde::Serialize;
use std::sync::Arc;

use crate::git;
use crate::pr_poll_scheduler::PrPollScheduler;
use crate::stack::inputs::{listed_project_branches, project_stack_links, stored_default_branches};
use crate::store::{self, Store};

use super::context::resolve_branch_repo_and_subpath;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrStatusEvent {
    pub(crate) branch_id: String,
    pub(crate) pr_state: String,
    pub(crate) pr_checks_status: String,
    pub(crate) pr_review_decision: Option<String>,
    pub(crate) pr_mergeable: bool,
    pub(crate) pr_draft: bool,
    pub(crate) pr_head_sha: Option<String>,
    pub(crate) pr_fetched_at: i64,
    pub(crate) failed_checks: Vec<git::FailedCheck>,
}

/// A branch's pull-request status as just fetched and cached. Sent only by
/// [`record_pr_status`].
pub(crate) const PR_STATUS_CHANGED_EVENT: &str = "pr-status-changed";

/// A branch's base was changed for it. The branch list is refetched on the
/// store's branch change as for any write; this is what lets a client say
/// that the base moved and why, since the diff, the commit list and the
/// review scope all change with it and nobody clicked anything.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BranchBaseChangedEvent {
    pub(crate) branch_id: String,
    /// The pull request whose base the branch now has.
    pub(crate) pr_number: u64,
    /// The base before the change, without `origin/`.
    pub(crate) from: String,
    /// The base after it, without `origin/`.
    pub(crate) to: String,
    /// What changed it: [`BASE_CHANGE_FROM_GITHUB`], the only source so far.
    pub(crate) source: &'static str,
}

/// A base that moved to follow its pull request on GitHub. Sent only by
/// [`record_pr_status`].
pub(crate) const BRANCH_BASE_CHANGED_EVENT: &str = "branch-base-changed";

/// [`BranchBaseChangedEvent::source`] for a base the poll took from GitHub.
pub(crate) const BASE_CHANGE_FROM_GITHUB: &str = "github";

/// The base to give a branch whose pull request was just fetched, as the
/// `origin/` ref the store keeps, or `None` to leave the stored base alone.
///
/// GitHub's base wins only while the pull request is open: it is what
/// reviewers see and what a merge will do. A merged or closed pull request's
/// base is history, and the stored base is then the one that counts. The
/// stored base is compared by name, so `main` and `origin/main` are the same
/// base and a row that has the bare spelling is not rewritten for it.
pub(crate) fn base_to_follow(pr_status: &git::PrStatus, seen_base: &str) -> Option<String> {
    if pr_status.state != "OPEN" {
        return None;
    }
    let base_ref = pr_status.base_ref.as_deref()?;
    if git::branch_name_without_origin(seen_base) == base_ref {
        return None;
    }
    Some(format!("origin/{base_ref}"))
}

/// The branch's pull request, while GitHub's base for it is the branch's
/// base: it links one that is not known to be merged or closed. One whose
/// state has not been fetched yet counts.
pub(crate) fn live_pull_request(branch: &store::Branch) -> Option<u64> {
    let settled = branch.pr_state.as_deref().is_some_and(|state| {
        state.eq_ignore_ascii_case("MERGED") || state.eq_ignore_ascii_case("CLOSED")
    });
    branch.pr_number.filter(|_| !settled)
}

/// The project of `branch_id` and the branches stacked directly on it that
/// have a pull request GitHub may retarget ([`live_pull_request`]), by id.
/// A branch the store no longer has answers with none.
pub(crate) fn stacked_pull_requests(
    store: &Store,
    branch_id: &str,
) -> Result<Option<(String, Vec<String>)>, String> {
    let Some(branch) = store.get_branch(branch_id).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let branches = listed_project_branches(store, &branch.project_id)?;
    let links = project_stack_links(
        store,
        &branch.project_id,
        &branches,
        &stored_default_branches(store),
    )?;
    let children = branches
        .iter()
        .filter(|(child, _)| {
            links
                .get(&child.id)
                .is_some_and(|link| link.parent_branch_id.as_deref() == Some(branch_id))
        })
        .filter(|(child, _)| live_pull_request(child).is_some())
        .map(|(child, _)| child.id.clone())
        .collect();
    Ok(Some((branch.project_id, children)))
}

/// Whether the branch's stored status already says pull request `pr_number`
/// is merged. A failed read answers yes: the nudge it gates is then left to
/// the poll's own interval.
fn already_merged(store: &Store, branch_id: &str, pr_number: u64) -> bool {
    match store.get_branch(branch_id) {
        Ok(Some(branch)) => {
            branch.pr_number == Some(pr_number)
                && branch
                    .pr_state
                    .as_deref()
                    .is_some_and(|state| state.eq_ignore_ascii_case("MERGED"))
        }
        Ok(None) => true,
        Err(e) => {
            log::warn!("Branch {branch_id}: could not read its stored PR state: {e}");
            true
        }
    }
}

/// Ask the poll for another round of the project of `branch_id`, whose pull
/// request was just seen merged, if a branch stacked on it has a pull
/// request: see the module docs. The nudge is the scheduler's `refresh_now`,
/// which is keyed by project, so the round refreshes the whole project once.
/// A merged branch with nothing stacked on it asks for nothing.
fn poll_stacked_pull_requests<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    branch_id: &str,
) {
    use tauri::Manager;

    let (project_id, children) = match stacked_pull_requests(store, branch_id) {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(e) => {
            log::warn!("Branch {branch_id}: could not read what is stacked on it: {e}");
            return;
        }
    };
    if children.is_empty() {
        return;
    }
    let Some(scheduler) = app_handle.try_state::<Arc<PrPollScheduler>>() else {
        return;
    };
    log::info!(
        "Branch {branch_id}: its pull request was merged; polling the {} pull request(s) \
         stacked on it again",
        children.len()
    );
    scheduler.force(project_id);
}

/// Core implementation of the single-branch PR status refresh, shared by the
/// `refresh_pr_status` command, the web-mode `dispatch()` arm, and the
/// session-completion side effects that run after a PR session finishes.
pub(crate) async fn refresh_pr_status_impl(
    store: Arc<Store>,
    app_handle: tauri::AppHandle,
    branch_id: String,
) -> Result<(), String> {
    // The branch, its project and its repo: the store, so off the runtime's
    // workers. Somebody asked for this refresh, so in the foreground lane.
    let (pr_number, github_repo, seen_base) = {
        let store = Arc::clone(&store);
        let branch_id = branch_id.clone();
        store::store_blocking(move || -> Result<(u64, String, String), String> {
            let branch = store
                .get_branch(&branch_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
            let pr_number = branch
                .pr_number
                .ok_or_else(|| "Branch does not have an associated PR".to_string())?;
            let project = store
                .get_project(&branch.project_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Project not found: {}", branch.project_id))?;
            let (github_repo, _) = resolve_branch_repo_and_subpath(&store, &project, &branch)?;
            Ok((pr_number, github_repo, branch.base_branch))
        })
        .await
        .map_err(|e| format!("refresh_pr_status read failed: {e}"))??
    };

    // Run the blocking gh CLI call on a background thread so we don't
    // block the Tauri IPC thread and starve other commands.
    let pr_status = {
        let github_repo = github_repo.clone();
        tauri::async_runtime::spawn_blocking(move || {
            git::fetch_pr_status_for_repo(&github_repo, pr_number)
        })
        .await
        .map_err(|e| format!("refresh_pr_status task failed: {e}"))?
    };
    let pr_status = match pr_status {
        Ok(status) => status,
        Err(e) => {
            log::error!(
                "refresh_pr_status failed for branch_id={}, pr_number={}: {}",
                branch_id,
                pr_number,
                e
            );
            return Err(e.to_string());
        }
    };
    // The write and the event are one handoff: a web client that goes away
    // while the write is pending drops this future, and the status it asked
    // for is still announced (see `record_pr_status`).
    let written = record_pr_status(
        &store,
        &app_handle,
        &branch_id,
        pr_number,
        &seen_base,
        pr_status,
        store::StoreLane::Foreground,
    )
    .await?
    .map_err(|e| e.to_string())?;
    if !written {
        // Relinked or unlinked during the fetch: this status is another PR's.
        log::debug!("refresh_pr_status: branch_id={branch_id} no longer links PR #{pr_number}");
    }

    Ok(())
}

/// Max concurrent PR-status fetches inside a single project refresh. Each fetch
/// spawns a `gh` subprocess + GitHub round-trip, so we cap the fan-out to avoid
/// a subprocess thundering herd while still resolving a project's PRs in ~1
/// round-trip's wall-clock instead of N (fully serial). The backend PR-poll
/// scheduler reuses this cap for a single pool shared across all the projects
/// it refreshes (see `pr_poll_scheduler`).
pub(crate) const PR_REFRESH_CONCURRENCY: usize = 6;

/// Core implementation shared by the `refresh_all_pr_statuses` command and the
/// backend PR-poll scheduler.
///
/// Fans the per-branch fetches out across the bounded `semaphore` pool instead
/// of awaiting them one at a time. The network fetch, the DB write and the
/// per-branch `pr-status-changed` emit run in the spawned tasks, gated by the
/// semaphore. A final `pr-statuses-refreshed` event is emitted and the number
/// of branches refreshed is returned.
///
/// No store call is made on the runtime's workers: the reads that say what to
/// refresh ([`branches_to_refresh`]) and each branch's write and event
/// ([`record_pr_status`]) run on the blocking pool, in `lane`. The command
/// passes the foreground lane, since somebody asked; the scheduler passes the
/// background lane, so a tick that finds many projects due leaves readers
/// free for the UI.
///
/// The semaphore is passed in (rather than created per call) so the scheduler
/// can share a single pool across every project it refreshes — a tick that
/// finds many projects due still caps total concurrent `gh` subprocesses.
pub(crate) async fn refresh_project_pr_statuses(
    store: &Arc<Store>,
    app_handle: &tauri::AppHandle,
    project_id: &str,
    semaphore: Arc<tokio::sync::Semaphore>,
    lane: store::StoreLane,
) -> Result<u32, String> {
    let branches_with_prs = {
        let store = Arc::clone(store);
        let project_id = project_id.to_string();
        lane.run(move || branches_to_refresh(&store, &project_id))
            .await
            .map_err(|e| format!("refresh_project_pr_statuses read failed: {e}"))??
    };

    let mut tasks = Vec::new();

    for PrBranch {
        branch_id,
        pr_number,
        github_repo,
        base_branch,
    } in branches_with_prs
    {
        let store = Arc::clone(store);
        let app_handle = app_handle.clone();
        let semaphore = Arc::clone(&semaphore);

        tasks.push(tauri::async_runtime::spawn(async move {
            // Hold a permit for the whole fetch so no more than
            // PR_REFRESH_CONCURRENCY `gh` round-trips are in flight at once.
            let _permit = semaphore
                .acquire_owned()
                .await
                .map_err(|e| format!("refresh_project_pr_statuses semaphore closed: {e}"))?;

            let pr_result = tauri::async_runtime::spawn_blocking(move || {
                git::fetch_pr_status_for_repo(&github_repo, pr_number)
            })
            .await
            .map_err(|e| format!("refresh_project_pr_statuses task failed: {e}"))?;

            match pr_result {
                Ok(pr_status) => {
                    let recorded = record_pr_status(
                        &store,
                        &app_handle,
                        &branch_id,
                        pr_number,
                        &base_branch,
                        pr_status,
                        lane,
                    )
                    .await?;
                    match recorded {
                        Ok(true) => Ok::<BranchRefresh, String>(BranchRefresh::Refreshed),
                        // Relinked or unlinked during the fetch: this status
                        // is another PR's, so it was not announced either.
                        // Nothing failed — the relink already wrote newer
                        // state.
                        Ok(false) => Ok(BranchRefresh::Skipped),
                        Err(e) => {
                            log::warn!(
                                "Failed to update PR status for branch {}: {}",
                                branch_id,
                                e
                            );
                            Ok(BranchRefresh::Failed)
                        }
                    }
                }
                Err(e) => {
                    log::warn!(
                        "Failed to fetch PR status for branch {} (PR #{}): {}",
                        branch_id,
                        pr_number,
                        e
                    );
                    Ok(BranchRefresh::Failed)
                }
            }
        }));
    }

    let refreshed_count = collect_branch_refresh_results(tasks).await?;

    crate::web_server::emit_to_all(app_handle, "pr-statuses-refreshed", project_id);

    Ok(refreshed_count)
}

/// A branch with a pull request to refresh, and the repo to ask about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrBranch {
    pub(crate) branch_id: String,
    pub(crate) pr_number: u64,
    pub(crate) github_repo: String,
    /// The branch's stored base as read here, before GitHub is asked: what
    /// the fetched base is compared against, and what the base must still be
    /// for the fetched one to be written over it.
    pub(crate) base_branch: String,
}

/// The project's branches that link a pull request, each with its repo.
/// All of a project refresh's reads, so [`refresh_project_pr_statuses`]
/// makes them in one handoff to the blocking pool. A branch whose repo
/// cannot be resolved is logged and left out.
pub(crate) fn branches_to_refresh(
    store: &Arc<Store>,
    project_id: &str,
) -> Result<Vec<PrBranch>, String> {
    let project = store
        .get_project(project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Project not found: {project_id}"))?;
    let branches = store
        .list_branches_for_project(project_id)
        .map_err(|e| e.to_string())?;
    let mut with_prs = Vec::new();
    for branch in branches {
        let Some(pr_number) = branch.pr_number else {
            continue;
        };
        match resolve_branch_repo_and_subpath(store, &project, &branch) {
            Ok((github_repo, _)) => with_prs.push(PrBranch {
                branch_id: branch.id,
                pr_number,
                github_repo,
                base_branch: branch.base_branch,
            }),
            Err(e) => log::warn!(
                "Failed to resolve repo for branch {} (PR #{}): {}",
                branch.id,
                pr_number,
                e
            ),
        }
    }
    Ok(with_prs)
}

/// Cache a fetched status on the branch row and tell every client about it
/// (`pr-status-changed`), as one piece of work on the blocking pool in
/// `lane`. The outer error is that work not running to its end; the inner
/// result is the store's: `false` when the branch no longer links
/// `pr_number`, so the status is another pull request's and nothing is
/// announced.
///
/// The event is sent by the work that wrote the row, not by the caller
/// once this returns. A caller can stop being polled while the write is
/// pending: a web arm is dropped when its browser disconnects. The write
/// still runs to its end on the blocking pool, and an event sent after the
/// `.await` would then never be sent. Clients would refetch the branch,
/// which the write publishes, but not learn which checks failed, which only
/// the event carries, until the next poll.
///
/// The same work moves the branch's base to the pull request's when the
/// pull request is open and targets another branch than `seen_base`, the
/// stored base the caller read before it asked GitHub
/// ([`base_to_follow`]). The write holds only if the branch still links
/// `pr_number` and still has that base
/// ([`Store::update_branch_base_for_pr`]), so a base changed in Staged
/// during the fetch is not put back. A base that was written is announced
/// with `branch-base-changed`, from here for the reason above. A base write
/// that fails is logged and does not fail the status: the stored base still
/// differs, so the next fetch tries again.
///
/// A status that says `MERGED` for the first time also nudges the poll for
/// the pull requests stacked on the branch ([`poll_stacked_pull_requests`]).
pub(crate) async fn record_pr_status<R: tauri::Runtime>(
    store: &Arc<Store>,
    app_handle: &tauri::AppHandle<R>,
    branch_id: &str,
    pr_number: u64,
    seen_base: &str,
    pr_status: git::PrStatus,
    lane: store::StoreLane,
) -> Result<Result<bool, store::StoreError>, String> {
    let store = Arc::clone(store);
    let app_handle = app_handle.clone();
    let branch_id = branch_id.to_string();
    let seen_base = seen_base.to_string();
    let pr_fetched_at = store::now_timestamp();
    lane.run(move || {
        let mergeable = pr_status.mergeable == "MERGEABLE";
        let followed_base = base_to_follow(&pr_status, &seen_base);
        // Read before the write below makes it true.
        let newly_merged =
            pr_status.state == "MERGED" && !already_merged(&store, &branch_id, pr_number);
        let written = store.update_branch_pr_status(
            &branch_id,
            Some(pr_number),
            Some(pr_status.state.clone()),
            Some(pr_status.checks_summary.state.clone()),
            pr_status.review_decision.clone(),
            Some(mergeable),
            Some(pr_status.is_draft),
            None,
            None,
            pr_status.head_sha.clone(),
            pr_status.title,
        )?;
        if written {
            if let Some(base) = followed_base {
                follow_base(
                    &store,
                    &app_handle,
                    &branch_id,
                    pr_number,
                    &seen_base,
                    &base,
                );
            }
            if newly_merged {
                poll_stacked_pull_requests(&store, &app_handle, &branch_id);
            }
            crate::web_server::emit_to_all(
                &app_handle,
                PR_STATUS_CHANGED_EVENT,
                PrStatusEvent {
                    branch_id,
                    pr_state: pr_status.state,
                    pr_checks_status: pr_status.checks_summary.state,
                    pr_review_decision: pr_status.review_decision,
                    pr_mergeable: mergeable,
                    pr_draft: pr_status.is_draft,
                    pr_head_sha: pr_status.head_sha,
                    pr_fetched_at,
                    failed_checks: pr_status.failed_checks,
                },
            );
        }
        Ok(written)
    })
    .await
    .map_err(|e| format!("PR status write for branch did not finish: {e}"))
}

/// Write `base` over the branch's stored base and announce it, if the branch
/// is still as it was read: see [`record_pr_status`], which runs this in its
/// handoff once the status itself is written.
fn follow_base<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    branch_id: &str,
    pr_number: u64,
    seen_base: &str,
    base: &str,
) {
    drop_upstream_on_followed_base(store, branch_id, seen_base);
    match store.update_branch_base_for_pr(branch_id, pr_number, seen_base, base) {
        Ok(true) => {
            let from = git::branch_name_without_origin(seen_base).to_string();
            let to = git::branch_name_without_origin(base).to_string();
            log::info!(
                "Branch {branch_id}: base changed from {from} to {to}, \
                 the base of PR #{pr_number} on GitHub"
            );
            crate::web_server::emit_to_all(
                app_handle,
                BRANCH_BASE_CHANGED_EVENT,
                BranchBaseChangedEvent {
                    branch_id: branch_id.to_string(),
                    pr_number,
                    from,
                    to,
                    source: BASE_CHANGE_FROM_GITHUB,
                },
            );
        }
        // The base was changed in Staged while GitHub answered, or the
        // branch was linked to another pull request since its status was
        // written a moment ago. Either is newer than this answer, and the
        // next fetch reads the branch as it is now.
        Ok(false) => log::debug!(
            "Branch {branch_id}: base no longer {seen_base}; not following PR #{pr_number} to {base}"
        ),
        Err(e) => log::warn!(
            "Branch {branch_id}: failed to follow PR #{pr_number} to base {base}: {e}"
        ),
    }
}

/// Drop the branch's upstream if it names `seen_base`, the base the branch
/// is about to leave for GitHub's: see
/// [`drop_upstream_on_base`](super::retarget::drop_upstream_on_base). This
/// is the case of a child made by hand with `git checkout -b child
/// origin/parent` and then adopted: when the parent merges and GitHub
/// retargets the child, the entry would otherwise turn into the child's
/// push target, the parent's branch.
///
/// For both writers that give a branch its pull request's base: the status
/// poll here, and "Link anyway" (`pr_detection::link_branch_pr`).
///
/// It goes before the base write, while it is still unread. A failure is
/// logged and does not stop the base following GitHub, whose base is the
/// pull request's whatever the checkout says.
pub(crate) fn drop_upstream_on_followed_base(store: &Store, branch_id: &str, seen_base: &str) {
    let dropped = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())
        .and_then(|branch| match branch {
            Some(branch) => super::retarget::drop_upstream_on_base(store, &branch, seen_base),
            None => Ok(false),
        });
    if let Err(e) = dropped {
        log::warn!(
            "Branch {branch_id}: could not drop the upstream on its old base {seen_base}: {e}"
        );
    }
}

/// How one branch's PR status refresh in [`refresh_project_pr_statuses`]
/// ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BranchRefresh {
    /// Fetched, written and emitted.
    Refreshed,
    /// Fetched, but the branch was relinked or unlinked during the fetch, so
    /// the status belonged to a PR it no longer links and wasn't written.
    /// Neither refreshed nor failed, as in the web `refresh_all_pr_statuses`
    /// arm: a project whose only PR branch was relinked mid-poll hasn't had a
    /// failed poll.
    Skipped,
    /// The fetch or the write failed.
    Failed,
}

pub(super) async fn collect_branch_refresh_results<T, E>(tasks: Vec<T>) -> Result<u32, String>
where
    T: std::future::Future<Output = Result<Result<BranchRefresh, String>, E>>,
    E: std::fmt::Display,
{
    let mut refreshed_count = 0u32;
    let mut failed_branch_count = 0u32;
    let mut task_errors = Vec::new();

    for task in tasks {
        match task.await {
            Ok(Ok(BranchRefresh::Refreshed)) => refreshed_count += 1,
            Ok(Ok(BranchRefresh::Skipped)) => {}
            Ok(Ok(BranchRefresh::Failed)) => failed_branch_count += 1,
            Ok(Err(e)) => {
                log::warn!("PR status refresh task failed: {e}");
                task_errors.push(e);
            }
            Err(e) => {
                let message = format!("PR status refresh task join failed: {e}");
                log::warn!("{message}");
                task_errors.push(message);
            }
        }
    }

    if refreshed_count == 0 && (failed_branch_count > 0 || !task_errors.is_empty()) {
        let mut errors = Vec::new();
        if failed_branch_count > 0 {
            errors.push(format!("{failed_branch_count} branch refreshes failed"));
        }
        errors.extend(task_errors);

        return Err(format!(
            "all PR status refresh tasks failed: {}",
            errors.join("; ")
        ));
    }

    Ok(refreshed_count)
}

/// Core implementation shared by the `clear_branch_pr_status` command, the
/// web-mode `dispatch()` arm, and the session-completion side effects that
/// run after a push session finishes.
pub(crate) fn clear_branch_pr_status_impl(
    store: &Store,
    app_handle: &tauri::AppHandle,
    branch_id: &str,
) -> Result<(), String> {
    store
        .update_branch_pr_status(
            branch_id, None, None, None, None, None, None, None, None, None, None,
        )
        .map_err(|e| e.to_string())?;

    crate::web_server::emit_to_all(app_handle, "pr-status-cleared", branch_id);

    Ok(())
}
