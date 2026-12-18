//! "Restack children": restack and force-push every branch stacked on a
//! branch, each one after the branch under it has been pushed.
//!
//! After a branch is rebased, amended or restacked and pushed, each branch
//! stacked on it still carries the commits it had before. A restack of one
//! of them ([`super::commit`]) leaves those behind, and needs the branch
//! under it on origin first: a branch is restacked onto `origin/<parent>`.
//! So a stack is restacked from the bottom up, with a push between levels.
//! This is that sequence as one request.
//!
//! It only puts rows on the branch queues. For each branch stacked on the
//! one it is asked about, at any depth, it queues the rebase that restacks
//! it and the force push behind that rebase. Each rebase waits on the push
//! of the branch under it (`PipelineExecution::depends_on_session_id`, see
//! `pipeline_dependency`): a queued or running push of the branch it was
//! asked about, for the branches directly on it, and the push this queued,
//! for the rest. A push that fails, is cancelled or is skipped takes the
//! branches above it with it and leaves the other branches alone.
//!
//! The branch it is asked about is not restacked or pushed here. It must be
//! on origin as it is, or have a push queued or running, which is what
//! "Rebase and force push" leaves behind.
//!
//! It is asked for by the user, from a branch card, and never started by
//! the app. [`RestackChildrenPlan`] is what the card shows before the user
//! confirms: the branches in the order they run, and the ones left out with
//! the reason.
//!
//! Two branches of one workspace clone are not a case of their own here.
//! A rebase checks its branch out in the clone before it runs and is held
//! while another branch of the clone has a session
//! (`ensure_pipeline_checkout`), like every rebase.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;

use crate::git;
use crate::session_queue::KickSource;
use crate::stack::bare;
use crate::stack::describe::{pull_request_is_merged, ProjectStacks, StackedOn};
use crate::stack::unpushed::{diverged_from_origin, Unpushed};
use crate::store::{self, PipelineKind, Store};

use super::commit::queue_restack_and_force_push_locked;
use super::push::branch_has_unpushed_commits;

/// What "Restack children" would queue for a branch.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RestackChildrenPlan {
    pub branch_id: String,
    pub branch_name: String,
    /// The branch has a push queued or running, and the branches directly
    /// on it wait for that push.
    pub waits_for_push: bool,
    /// The branches to restack and force-push, in the order they run: a
    /// branch after the one it is stacked on.
    pub steps: Vec<RestackStep>,
    /// The branches stacked on the branch that are not restacked.
    pub left_out: Vec<RestackLeftOut>,
}

/// One branch a "Restack children" restacks and force-pushes.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RestackStep {
    pub branch_id: String,
    pub branch_name: String,
    /// The branch it is stacked on.
    pub parent_branch_id: String,
    /// That branch's name on origin, which this one is restacked onto.
    pub onto: String,
    /// Levels above the branch that was asked about; 1 for a branch
    /// directly on it.
    pub depth: u32,
}

/// A branch stacked on the branch that a "Restack children" leaves as it
/// is, and why.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RestackLeftOut {
    pub branch_id: String,
    pub branch_name: String,
    pub reason: String,
}

/// The rows a "Restack children" put on a branch's queue, or found there
/// from an earlier request.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedRestackStep {
    pub branch_id: String,
    pub branch_name: String,
    pub rebase_session_id: String,
    pub push_session_id: String,
}

/// What a "Restack children" queued.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RestackChildrenResponse {
    /// In the order they run. Every row is queued; the queue starts the
    /// ones that wait on nothing.
    pub queued: Vec<QueuedRestackStep>,
    pub left_out: Vec<RestackLeftOut>,
}

/// A plan and the session its first level waits on.
#[derive(Debug)]
struct ResolvedPlan {
    plan: RestackChildrenPlan,
    /// The push of the branch that was asked about, when it has one queued
    /// or running.
    push_session_id: Option<String>,
}

/// What "Restack children" would queue for `branch_id`, or why it cannot
/// be asked for, in words for the user.
///
/// Store reads, the git reads that resolve a stack, and up to two more to
/// see whether the branch is pushed, so not for a runtime worker.
pub(crate) fn plan_restack_of_children(
    store: &Arc<Store>,
    branch_id: &str,
) -> Result<RestackChildrenPlan, String> {
    resolve_plan(store, branch_id).map(|resolved| resolved.plan)
}

/// What "Restack children" says of a branch that is not on origin as its
/// checkout has it. Which of the three it is decides the advice: a branch
/// behind a rewrite on origin is not to be pushed, since that would need
/// force and would undo the rewrite.
///
/// A workspace's branch is not read a second time and gets the words for a
/// branch that is ahead.
fn unpushed_root_refusal(store: &Store, root: &store::Branch) -> String {
    let name = &root.branch_name;
    let restacked = "branches stacked on it are restacked onto it as origin has it. Nothing was \
                     queued.";
    let checkout = (root.branch_type != store::BranchType::Remote)
        .then(|| store.get_workdir_for_branch(&root.id).ok().flatten())
        .flatten();
    let Some(checkout) = checkout else {
        return format!(
            "Push '{name}' first: it has commits that are not on origin, and the {restacked}"
        );
    };
    let worktree = Path::new(&checkout.path);
    let name_on_origin = git::upstream_branch_name(worktree, name, &root.base_branch);
    match Unpushed::read(worktree, &name_on_origin) {
        Unpushed::NotOnOrigin => {
            format!("Push '{name}' first: it is not on origin, and the {restacked}")
        }
        Unpushed::Ahead => format!(
            "Push '{name}' first: it has commits that are not on origin, and the {restacked}"
        ),
        Unpushed::Diverged => format!(
            "{} The {restacked}",
            diverged_from_origin(name, &name_on_origin)
        ),
    }
}

fn resolve_plan(store: &Arc<Store>, branch_id: &str) -> Result<ResolvedPlan, String> {
    crate::project_transfer::ensure_branch_not_transferring(branch_id)?;
    let root = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
    let stacks = ProjectStacks::read(store, &root.project_id)?;
    let name = &root.branch_name;

    let has_children = stacks
        .place(&root.id)
        .is_some_and(|place| !place.above.is_empty());
    if !has_children {
        return Err(format!(
            "No branch of this project is stacked on '{name}', so there is nothing to restack."
        ));
    }
    if pull_request_is_merged(&root) {
        let base = bare(&root.base_branch);
        return Err(format!(
            "'{name}' has been merged, so the branches stacked on it are not restacked onto it. \
             Retarget each of them to '{base}' and restack it from its card. Nothing was queued."
        ));
    }

    let push_session_id = active_push_session(store, &root.id)?;
    if push_session_id.is_none() {
        match branch_has_unpushed_commits(store, &root.id) {
            Ok(false) => {}
            Ok(true) => return Err(unpushed_root_refusal(store, &root)),
            Err(e) => {
                return Err(format!(
                    "Could not tell whether '{name}' is pushed, so nothing was queued: {e}"
                ))
            }
        }
    }

    // Stack order puts a branch after the one it is stacked on, so one pass
    // has settled every parent before its children are reached.
    let mut depths: HashMap<&str, u32> = HashMap::from([(root.id.as_str(), 0)]);
    let mut left: HashMap<&str, &str> = HashMap::new();
    let mut steps = Vec::new();
    let mut left_out = Vec::new();
    for branch in stacks.branches() {
        let Some(StackedOn::ProjectBranch {
            branch: parent,
            name_on_origin,
        }) = stacks.place(&branch.id).and_then(|place| place.on)
        else {
            continue;
        };
        if let Some(parent_name) = left.get(parent.id.as_str()).copied() {
            left.insert(&branch.id, &branch.branch_name);
            left_out.push(RestackLeftOut {
                branch_id: branch.id.clone(),
                branch_name: branch.branch_name.clone(),
                reason: format!("It is stacked on '{parent_name}', which is left out."),
            });
            continue;
        }
        let Some(parent_depth) = depths.get(parent.id.as_str()).copied() else {
            // Not above the branch that was asked about.
            continue;
        };
        match left_out_reason(store, branch)? {
            Some(reason) => {
                left.insert(&branch.id, &branch.branch_name);
                left_out.push(RestackLeftOut {
                    branch_id: branch.id.clone(),
                    branch_name: branch.branch_name.clone(),
                    reason,
                });
            }
            None => {
                depths.insert(&branch.id, parent_depth + 1);
                steps.push(RestackStep {
                    branch_id: branch.id.clone(),
                    branch_name: branch.branch_name.clone(),
                    parent_branch_id: parent.id.clone(),
                    onto: name_on_origin.to_string(),
                    depth: parent_depth + 1,
                });
            }
        }
    }

    Ok(ResolvedPlan {
        plan: RestackChildrenPlan {
            branch_id: root.id.clone(),
            branch_name: root.branch_name.clone(),
            waits_for_push: push_session_id.is_some(),
            steps,
            left_out,
        },
        push_session_id,
    })
}

/// The branch's newest push that has not ended: a queued one, else one that
/// is running (or disconnected, with its remote turn possibly still going).
///
/// It is what the branches directly on the branch wait for. The newest,
/// because it is the one that leaves origin as the branch will be: the
/// force push queued behind a rebase is newer than a push that is running.
fn active_push_session(store: &Store, branch_id: &str) -> Result<Option<String>, String> {
    let is_push = |session: &store::Session| {
        session
            .pipeline
            .as_ref()
            .is_some_and(|pipeline| pipeline.kind.as_ref() == Some(&PipelineKind::Push))
    };
    let queued = store
        .get_queued_sessions_for_branch(branch_id)
        .map_err(|e| e.to_string())?;
    if let Some(push) = queued.iter().rev().find(|session| is_push(session)) {
        return Ok(Some(push.id.clone()));
    }
    let busy = store
        .get_busy_sessions_for_branch(branch_id)
        .map_err(|e| e.to_string())?;
    Ok(busy
        .iter()
        .rev()
        .find(|session| is_push(session))
        .map(|session| session.id.clone()))
}

/// Why a branch stacked on the branch is not restacked, if it is not.
/// Everything stacked on such a branch is left out with it.
fn left_out_reason(store: &Arc<Store>, branch: &store::Branch) -> Result<Option<String>, String> {
    if pull_request_is_merged(branch) {
        return Ok(Some(
            "Its pull request is merged, so it is not rebased or pushed again.".to_string(),
        ));
    }
    if crate::branches::pr_head_is_in_fork(store, branch)? {
        return Ok(Some(
            "Its pull request's branch is in a fork, which is not force-pushed from here."
                .to_string(),
        ));
    }
    if crate::session_commands::branch_waits_for_provisioning(store, branch)? {
        return Ok(Some(match branch.branch_type {
            store::BranchType::Local => "It has no worktree to restack in.".to_string(),
            store::BranchType::Remote => "Its workspace is not running.".to_string(),
        }));
    }
    Ok(None)
}

/// Queue the restack and the force push of every branch stacked on
/// `branch_id`, each gated on the push of the branch under it, and kick the
/// branches so the queue starts what waits on nothing.
///
/// Nothing is started here and nothing is waited for. The rows of one
/// branch go in under that branch's launch lock; no two locks are held
/// together. A repeat of the request finds the rows still queued from the
/// first.
///
/// A branch whose rows cannot be written is reported as left out, with
/// what is stacked on it, and the branches before it stay queued. With
/// nothing queued at all, the first reason is the error.
///
/// Not for a runtime worker: see [`plan_restack_of_children`].
pub(crate) fn queue_restack_of_children<R: tauri::Runtime>(
    store: &Arc<Store>,
    app_handle: &tauri::AppHandle<R>,
    branch_id: &str,
    provider: Option<&str>,
) -> Result<RestackChildrenResponse, String> {
    let ResolvedPlan {
        plan,
        push_session_id,
    } = resolve_plan(store, branch_id)?;
    if plan.steps.is_empty() {
        let reasons: Vec<String> = plan
            .left_out
            .iter()
            .map(|left| format!("'{}': {}", left.branch_name, left.reason))
            .collect();
        return Err(format!(
            "None of the branches stacked on '{}' can be restacked. {} Nothing was queued.",
            plan.branch_name,
            reasons.join(" ")
        ));
    }

    // The push each queued branch's children wait on.
    let mut pushes: HashMap<&str, String> = HashMap::new();
    let mut queued = Vec::new();
    let mut left_out = plan.left_out.clone();
    let mut first_failure = None;
    for step in &plan.steps {
        let depends_on = if step.parent_branch_id == plan.branch_id {
            push_session_id.as_deref()
        } else {
            match pushes.get(step.parent_branch_id.as_str()) {
                Some(push) => Some(push.as_str()),
                None => {
                    // Its parent failed below; it has nothing to wait on.
                    left_out.push(RestackLeftOut {
                        branch_id: step.branch_id.clone(),
                        branch_name: step.branch_name.clone(),
                        reason: "It is stacked on a branch that could not be queued.".to_string(),
                    });
                    continue;
                }
            }
        };
        let rows = {
            let launch_lock =
                crate::session_commands::branch_session_launch_lock_for(&step.branch_id);
            let _guard = launch_lock.lock().unwrap();
            queue_restack_and_force_push_locked(store, &step.branch_id, provider, depends_on)
        };
        match rows {
            Ok(rows) => {
                pushes.insert(&step.branch_id, rows.push_session_id.clone());
                queued.push(QueuedRestackStep {
                    branch_id: step.branch_id.clone(),
                    branch_name: step.branch_name.clone(),
                    rebase_session_id: rows.rebase_session_id,
                    push_session_id: rows.push_session_id,
                });
            }
            Err(reason) => {
                log::warn!(
                    "Could not queue the restack of branch {}: {reason}",
                    step.branch_id
                );
                first_failure.get_or_insert_with(|| reason.clone());
                left_out.push(RestackLeftOut {
                    branch_id: step.branch_id.clone(),
                    branch_name: step.branch_name.clone(),
                    reason: format!("Its restack could not be queued: {reason}"),
                });
            }
        }
    }

    // After every row is in, so a push that ends quickly finds the rows
    // that wait on it.
    for step in &queued {
        crate::session_queue::kick(app_handle, &step.branch_id, KickSource::RestackQueued);
    }
    match first_failure {
        Some(reason) if queued.is_empty() => Err(reason),
        _ => Ok(RestackChildrenResponse { queued, left_out }),
    }
}
