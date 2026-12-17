//! Queue gates for pipelines that may only run once another session succeeded.
//!
//! "Rebase and force push" queues its force push up front, behind the rebase,
//! with [`PipelineExecution::depends_on_session_id`] pointing at the rebase. A
//! durable queued row is what lets every client see (and cancel) the pending
//! push, and lets it survive the requesting client going away. FIFO order alone
//! is not enough, though: the drain starts the next row however the previous
//! one ended, and a force push after a failed rebase is exactly what the user
//! picked this action to avoid. So the branch drain and "Start now" both ask
//! this module before starting a row that carries a dependency.
//!
//! A `completed` status is not proof the rebase finished. The conflict handoff
//! tells the agent to leave an unresolvable rebase in progress, and that turn
//! still ends `completed`. The worktree is the authority instead: HEAD has to be
//! back on the branch, and the branch has to contain the ref it was rebased
//! onto.
//!
//!
//! "Restack children" uses the same edge across branches. A branch's restack
//! waits for the push of the branch it is stacked on, since it is restacked
//! onto that branch as origin has it. Three things differ for a dependency
//! on another branch:
//!
//! - **What a `completed` push proves.** A push that failed for a reason
//!   other than a rejection is handed to the agent, and that turn ends
//!   `completed` whether or not the agent pushed. So the pushed branch's
//!   checkout is asked: it must have no commits origin lacks.
//! - **Who starts the row.** The end of the dependency drains the
//!   dependency's branch, not the one the row waits on. The queue kicker
//!   looks for such rows after every drain and kicks their branches
//!   (`BranchQueueKicker::wake_rows_with_ended_dependency`).
//! - **Who skips the rows behind a skipped row.** On one branch the drain
//!   that skips a row goes on to the next. Here the rows behind are on other
//!   branches, so a skip settles everything queued behind the row at once
//!   ([`skip_dependent_session`]), down the whole stack, and kicks the
//!   branches it touched. A sibling's rows wait on another session and are
//!   left alone.
//!
//! [`PipelineExecution::depends_on_session_id`]: crate::store::PipelineExecution::depends_on_session_id

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::session_runner::SessionStatusEvent;
use crate::store::{self, PipelineKind, SessionStatus, Store};

/// What a queued row's dependency allows right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DependencyGate {
    /// No dependency, or it finished the way the row needs.
    Ready,
    /// The dependency is still queued or running. The reason is user-facing.
    Waiting(String),
    /// The dependency can no longer be satisfied, so the row should never run.
    /// The reason is user-facing and is recorded on the skipped row.
    Unmet(String),
}

fn dependency_session_id(session: &store::Session) -> Option<&str> {
    session.pipeline.as_ref()?.depends_on_session_id.as_deref()
}

fn pipeline_kind(session: &store::Session) -> Option<&PipelineKind> {
    session
        .pipeline
        .as_ref()
        .and_then(|pipeline| pipeline.kind.as_ref())
}

fn is_rebase(session: &store::Session) -> bool {
    pipeline_kind(session) == Some(&PipelineKind::Rebase)
}

fn is_push(session: &store::Session) -> bool {
    pipeline_kind(session) == Some(&PipelineKind::Push)
}

/// Every reason a row is skipped for starts with this, which is how a
/// dependency that was itself skipped is told from one the user cancelled
/// (see [`skipped_dependency_reason`]).
const SKIPPED_BECAUSE: &str = "Skipped because";

/// How a reason names the dependency, for a row on `branch_id`.
struct DependencyName {
    /// "rebase", "push of 'feat-a'", or "session it was waiting on".
    noun: String,
    /// The dependency is a session of another branch.
    elsewhere: bool,
}

impl DependencyName {
    /// The name for a dependency that no longer exists.
    fn unknown() -> Self {
        Self {
            noun: "session it was waiting on".to_string(),
            elsewhere: false,
        }
    }

    fn of(store: &Store, branch_id: &str, dependency: &store::Session) -> Self {
        // Its branch, when that is not the row's own. A dependency with no
        // branch, or one whose branch cannot be read, is named as if it
        // were on the row's.
        let other_branch = dependency
            .branch_id
            .as_deref()
            .filter(|dependency_branch| *dependency_branch != branch_id)
            .map(|dependency_branch| {
                store
                    .get_branch(dependency_branch)
                    .ok()
                    .flatten()
                    .map(|branch| branch.branch_name)
            });
        let elsewhere = other_branch.is_some();
        let noun = if is_rebase(dependency) {
            "rebase"
        } else if is_push(dependency) {
            "push"
        } else {
            "session it was waiting on"
        };
        let noun = match other_branch.flatten() {
            Some(branch_name) if noun != "session it was waiting on" => {
                format!("{noun} of '{branch_name}'")
            }
            _ => noun.to_string(),
        };
        Self { noun, elsewhere }
    }
}

/// Why a row is skipped when the session it waits on was itself skipped
/// with `reason`.
///
/// On the dependency's own branch the row is part of the same request (the
/// force push behind a rebase), so it carries the reason as it is. On
/// another branch the reason would be about a session the reader cannot
/// see, so the row says which branch's session did not happen. That branch
/// has the cause.
fn skipped_dependency_reason(name: &DependencyName, reason: &str) -> String {
    if name.elsewhere {
        format!("{SKIPPED_BECAUSE} the {} was skipped.", name.noun)
    } else {
        reason.to_string()
    }
}

/// The gate as far as the dependency's status alone can answer it.
///
/// `None` means the dependency completed and its outcome still has to be
/// checked against a checkout (see [`evaluate_dependency_gate`]).
fn status_gate(
    dependency: Option<&store::Session>,
    name: &DependencyName,
) -> Option<DependencyGate> {
    let Some(dependency) = dependency else {
        return Some(DependencyGate::Unmet(format!(
            "{SKIPPED_BECAUSE} the session it was waiting on no longer exists."
        )));
    };
    let noun = &name.noun;
    match dependency.status {
        // A disconnected dependency may still be running on its workstation,
        // and a paused one resumes on its own, whether it hit a provider
        // limit or, with `rate_limit_kind = "network"`, its prompt failed on
        // the network. Neither has finished yet.
        SessionStatus::Queued
        | SessionStatus::Running
        | SessionStatus::Disconnected
        | SessionStatus::Paused => Some(DependencyGate::Waiting(format!(
            "This waits for the {noun} to finish first."
        ))),
        SessionStatus::Error => Some(DependencyGate::Unmet(format!(
            "{SKIPPED_BECAUSE} the {noun} failed."
        ))),
        SessionStatus::Cancelled => Some(DependencyGate::Unmet(
            match dependency.error_message.as_deref() {
                // Skipped for its own dependency, not stopped by the user.
                Some(reason) if reason.starts_with(SKIPPED_BECAUSE) => {
                    skipped_dependency_reason(name, reason)
                }
                _ => format!("{SKIPPED_BECAUSE} the {noun} was cancelled."),
            },
        )),
        SessionStatus::Completed => None,
    }
}

/// Decide whether a queued row's dependency lets it start.
///
/// Rows without a dependency are always `Ready`. A completed rebase
/// dependency is checked against the branch's checkout, and a completed
/// push against the checkout of the branch it pushed. On a remote branch
/// either is a workspace round trip, so the git reads run on a blocking
/// thread.
pub(crate) async fn evaluate_dependency_gate(
    store: &Arc<Store>,
    branch_id: &str,
    session: &store::Session,
) -> Result<DependencyGate, String> {
    let Some(dependency_id) = dependency_session_id(session) else {
        return Ok(DependencyGate::Ready);
    };
    let dependency = store
        .get_session(dependency_id)
        .map_err(|e| e.to_string())?;
    let name = dependency
        .as_ref()
        .map_or_else(DependencyName::unknown, |dependency| {
            DependencyName::of(store, branch_id, dependency)
        });
    if let Some(gate) = status_gate(dependency.as_ref(), &name) {
        return Ok(gate);
    }
    let dependency = dependency.expect("status_gate answers for a missing dependency");

    let outcome = if is_rebase(&dependency) {
        let rebase_target = dependency
            .pipeline
            .as_ref()
            .and_then(|pipeline| pipeline.rebase_target.clone());
        let store = Arc::clone(store);
        let branch_id = branch_id.to_string();
        tauri::async_runtime::spawn_blocking(move || {
            check_rebase_landed(&store, &branch_id, rebase_target.as_deref())
        })
        .await
        .map_err(|e| format!("Rebase outcome check failed: {e}"))?
    } else if is_push(&dependency) {
        // The branch the push was of: the row's own when the session names
        // none.
        let pushed_branch_id = dependency
            .branch_id
            .clone()
            .unwrap_or_else(|| branch_id.to_string());
        let store = Arc::clone(store);
        tauri::async_runtime::spawn_blocking(move || {
            check_push_landed(&store, &pushed_branch_id, &name.noun)
        })
        .await
        .map_err(|e| format!("Push outcome check failed: {e}"))?
    } else {
        Ok(())
    };

    Ok(match outcome {
        Ok(()) => DependencyGate::Ready,
        Err(reason) => DependencyGate::Unmet(reason),
    })
}

/// The other branch whose session a queued row is waiting on, by name, for
/// the row's label in the timeline: "Restack children" queues a restack
/// that starts once the branch it is stacked on has been pushed.
///
/// `None` for a row that is not queued, has no dependency, or waits on a
/// session of its own branch, and once the dependency has ended: the row
/// is then about to start or to be skipped.
pub(crate) fn waits_on_branch(
    store: &Store,
    branch_id: &str,
    session: &store::Session,
) -> Option<String> {
    if session.status != SessionStatus::Queued {
        return None;
    }
    let dependency = store
        .get_session(dependency_session_id(session)?)
        .ok()
        .flatten()?;
    let name = DependencyName::of(store, branch_id, &dependency);
    if !name.elsewhere
        || !matches!(
            status_gate(Some(&dependency), &name),
            Some(DependencyGate::Waiting(_))
        )
    {
        return None;
    }
    store
        .get_branch(dependency.branch_id.as_deref()?)
        .ok()
        .flatten()
        .map(|branch| branch.branch_name)
}

/// Check that the branch a completed push was of has nothing left to push.
///
/// A push that was rejected ends in `error`. One that failed for another
/// reason is handed to the agent, and that turn ends `completed` whatever
/// the agent did, so the status does not say the push happened. What is
/// waiting on it is a restack onto this branch as origin has it, which
/// would otherwise go ahead on the commits the push was meant to replace.
///
/// The read is of the clone's remote-tracking ref, which the push itself
/// moves. Nothing is fetched. `Err` carries the user-facing skip reason,
/// and a check that cannot run reads as not pushed, as for a rebase.
fn check_push_landed(store: &Arc<Store>, branch_id: &str, noun: &str) -> Result<(), String> {
    match crate::prs::branch_has_unpushed_commits(store, branch_id) {
        Ok(false) => Ok(()),
        Ok(true) => Err(format!(
            "{SKIPPED_BECAUSE} the {noun} did not finish: the branch still has commits that are not on origin."
        )),
        Err(e) => Err(format!(
            "{SKIPPED_BECAUSE} the {noun} could not be confirmed: {e}"
        )),
    }
}

/// Check the branch's own checkout for a finished rebase onto
/// `origin/<rebase_target>` (or the branch's base when `None`).
///
/// `Err` carries the user-facing skip reason. A check that cannot run reads as
/// unfinished: pushing on a guess is the direction this gate exists to avoid.
fn check_rebase_landed(
    store: &Arc<Store>,
    branch_id: &str,
    rebase_target: Option<&str>,
) -> Result<(), String> {
    let unconfirmed = |e: String| format!("Skipped because the rebase could not be confirmed: {e}");
    let ctx = crate::prs::resolve_branch_pipeline_context(store, branch_id).map_err(unconfirmed)?;
    let target_ref = crate::git::origin_ref_for_branch(
        rebase_target
            .unwrap_or_else(|| crate::git::branch_name_without_origin(&ctx.branch.base_branch)),
    );
    let branch_name = crate::git::branch_name_without_origin(&ctx.branch.branch_name);
    let git = crate::branches::git_runner(
        &ctx.working_dir,
        ctx.workspace_name.as_deref(),
        ctx.remote_working_dir
            .as_deref()
            .and_then(|dir| dir.to_str())
            .map(str::to_string),
    );
    rebase_outcome(&git, branch_name, &target_ref)
}

/// The worktree half of [`check_rebase_landed`], over any git runner.
///
/// Every rebase backend detaches HEAD while it works, so HEAD back on the
/// branch means no rebase is stopped mid-way. Containing the target is what
/// tells a finished rebase from one the agent aborted (HEAD is back on the
/// branch then too, unmoved) or one whose fetch never recovered.
fn rebase_outcome<F>(git: &F, branch_name: &str, target_ref: &str) -> Result<(), String>
where
    F: Fn(&[&str]) -> Result<String, String>,
{
    let on_branch = git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
        .is_ok_and(|head| head.trim() == branch_name);
    if !on_branch {
        return Err(format!(
            "Skipped because the rebase did not finish: HEAD is not on {branch_name}, so the rebase is likely still in progress."
        ));
    }

    let range = format!("HEAD..{target_ref}");
    let missing = git(&["rev-list", "--count", &range])
        .map_err(|e| format!("Skipped because the rebase could not be confirmed: {e}"))?;
    if missing.trim() != "0" {
        return Err(format!(
            "Skipped because the rebase did not finish: {branch_name} is not on top of {target_ref}."
        ));
    }
    Ok(())
}

/// The `sessionType` a skipped row's status event carries, matching what its
/// running event would have said.
fn session_type_for(session: &store::Session) -> &'static str {
    match pipeline_kind(session) {
        Some(PipelineKind::Push) => "push",
        Some(PipelineKind::Pull) => "pull",
        Some(PipelineKind::Rebase | PipelineKind::Squash) | None => "commit",
    }
}

/// Cancel a queued row whose dependency is unmet, recording `reason`, tell
/// every client, and skip what is queued behind it.
///
/// Returns whether this call cancelled it. `false` means the row already left
/// the queue (a concurrent start or cancel won), which the caller treats like
/// any other row that moved under it. Nothing behind it is touched then: the
/// row may be running, and what waits on it waits for how it ends.
///
/// The rows behind it are every queued row that waits on it, and on those,
/// on any branch: a skipped restack takes its force push with it, and the
/// restacks of the branches stacked on that branch, and theirs. Each is
/// cancelled with its own reason (see [`skipped_dependency_reason`]). A
/// branch one of them was on is kicked, since the row may have been all
/// that held the rows queued behind it there.
pub(crate) fn skip_dependent_session<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    session: &store::Session,
    branch_id: &str,
    reason: &str,
) -> Result<bool, String> {
    if !skip_queued_row(store, app_handle, session, branch_id, reason)? {
        return Ok(false);
    }
    let behind = skip_rows_waiting_on(store, app_handle, session, branch_id, reason)?;
    kick_branches_that_lost_a_row(app_handle, behind);
    Ok(true)
}

fn kick_branches_that_lost_a_row<R: tauri::Runtime>(
    app_handle: &tauri::AppHandle<R>,
    branches: BTreeSet<String>,
) {
    for branch_id in branches {
        crate::session_queue::kick(
            app_handle,
            &branch_id,
            crate::session_queue::KickSource::DependentsSkipped,
        );
    }
}

/// [`skip_dependent_session`] for the one row: the write and the event.
fn skip_queued_row<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    session: &store::Session,
    branch_id: &str,
    reason: &str,
) -> Result<bool, String> {
    let skipped = store
        .transition_from_queued(&session.id, SessionStatus::Cancelled, Some(reason), None)
        .map_err(|e| e.to_string())?;
    if !skipped {
        return Ok(false);
    }

    log::info!(
        "Skipped queued session {} on branch {branch_id}: {reason}",
        session.id
    );
    let project_id = store
        .get_branch(branch_id)
        .ok()
        .flatten()
        .map(|branch| branch.project_id);
    crate::web_server::emit_to_all(
        app_handle,
        "session-status-changed",
        SessionStatusEvent {
            session_id: session.id.clone(),
            status: "cancelled".to_string(),
            error_message: Some(reason.to_string()),
            completion_reason: None,
            rate_limit_resets_at: None,
            rate_limit_kind: None,
            branch_id: Some(branch_id.to_string()),
            project_id,
            session_type: Some(session_type_for(session).to_string()),
            dependency_skipped: true,
        },
    );
    Ok(true)
}

/// Skip every queued row that waits on `skipped`, a row on `branch_id` that
/// was just skipped with `reason`, and the rows that wait on those. Returns
/// the branches those rows were on, for the caller to kick.
///
/// A worklist and not a recursion: a stack can be deep, and each skip takes
/// a row out of `queued`, so the walk ends.
fn skip_rows_waiting_on<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    skipped: &store::Session,
    branch_id: &str,
    reason: &str,
) -> Result<BTreeSet<String>, String> {
    let mut pending = vec![(skipped.clone(), branch_id.to_string(), reason.to_string())];
    let mut touched = BTreeSet::new();
    while let Some((dependency, dependency_branch, dependency_reason)) = pending.pop() {
        let dependents = store
            .get_queued_sessions_depending_on(&dependency.id)
            .map_err(|e| e.to_string())?;
        for dependent in dependents {
            // Every row on the branch queue names its branch. One that
            // names none is on no queue this module settles.
            let Some(dependent_branch) = dependent.branch_id.clone() else {
                continue;
            };
            let name = DependencyName::of(
                store,
                &dependent_branch,
                // The skip did not change which branch the row is on.
                &store::Session {
                    branch_id: Some(dependency_branch.clone()),
                    ..dependency.clone()
                },
            );
            let reason = skipped_dependency_reason(&name, &dependency_reason);
            if skip_queued_row(store, app_handle, &dependent, &dependent_branch, &reason)? {
                touched.insert(dependent_branch.clone());
                pending.push((dependent, dependent_branch, reason));
            }
        }
    }
    Ok(touched)
}

/// Skip the queued rows waiting on a dependency that was just cancelled while
/// still queued, on any branch, and what waits on them. A branch other than
/// the dependency's that lost a row is kicked.
///
/// Cancelling a queued row writes its status without draining the branch, so
/// without this the dependent row would sit until some unrelated session on
/// the branch finished — and, being queued, keep every new request on the
/// branch queued behind it in the meantime.
pub(crate) fn skip_dependents_of_cancelled<R: tauri::Runtime>(
    store: &Store,
    app_handle: &tauri::AppHandle<R>,
    dependency_id: &str,
) -> Result<(), String> {
    let dependency = store
        .get_session(dependency_id)
        .map_err(|e| e.to_string())?;
    let Some(dependency) = dependency else {
        return Ok(());
    };

    let dependents = store
        .get_queued_sessions_depending_on(dependency_id)
        .map_err(|e| e.to_string())?;
    let mut lost_a_row = BTreeSet::new();
    for dependent in &dependents {
        let Some(branch_id) = dependent.branch_id.as_deref() else {
            continue;
        };
        let name = DependencyName::of(store, branch_id, &dependency);
        let Some(DependencyGate::Unmet(reason)) = status_gate(Some(&dependency), &name) else {
            continue;
        };
        if !skip_queued_row(store, app_handle, dependent, branch_id, &reason)? {
            continue;
        }
        // The caller kicks the branch of the session it cancelled. A row of
        // another branch may have been all that held its own branch's
        // queue, and nothing else says so there.
        if dependency.branch_id.as_deref() != Some(branch_id) {
            lost_a_row.insert(branch_id.to_string());
        }
        lost_a_row.extend(skip_rows_waiting_on(
            store, app_handle, dependent, branch_id, &reason,
        )?);
    }
    kick_branches_that_lost_a_row(app_handle, lost_a_row);
    Ok(())
}

#[cfg(test)]
mod tests;
