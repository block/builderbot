//! Timeline — branch timeline construction and related commands.
//!
//! `get_branch_timeline` always uses `FetchMode::Never` so it returns
//! instantly from locally-cached refs. Git state rows show stale-but-present
//! data until refreshed.
//!
//! `refresh_branch_git_state` runs a TTL-gated `git fetch` + ref comparison
//! and emits a `git-state-updated` event that the frontend merges into the
//! existing timeline.

mod commit_delete;
mod git_state_follow_up;

use crate::blox::ExecMode;
use crate::git;
use crate::session_runner;
use crate::stack::git_flag_inputs::{branch_stack_flags_inputs, ProjectStackFlags};
use crate::store::{CommentAuthor, CommentType, Review, Store};
use crate::{
    blox, branches, BranchTimeline, CommitTimelineItem, ImageTimelineItem, NoteTimelineItem,
    ReviewTimelineItem,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// TTL for cached git user identity lookups (5 minutes).
const GIT_USER_IDENTITY_TTL_MS: u128 = 300_000;

#[derive(Debug, Clone)]
struct GitUserIdentity {
    name: Option<String>,
    email: Option<String>,
}

#[derive(Debug, Clone)]
struct GitUserIdentityCacheEntry {
    identity: GitUserIdentity,
    fetched_at: u128,
}

fn git_user_identity_cache() -> &'static Mutex<HashMap<String, GitUserIdentityCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, GitUserIdentityCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The identity a build just read, remembered for the next one.
///
/// Every build reads `user.name` / `user.email` inside a git call it makes
/// anyway — the one `git config` read locally, the batch script on a
/// workspace — so the cache no longer saves a spawn or a round trip. It
/// stands in when that read fails (`read` is `None`), so a transient failure
/// doesn't un-mark the user's commits for one paint.
fn remember_git_user_identity(cache_key: &str, read: Option<GitUserIdentity>) -> GitUserIdentity {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    if let Some(identity) = read {
        if let Ok(mut cache) = git_user_identity_cache().lock() {
            cache.insert(
                cache_key.to_string(),
                GitUserIdentityCacheEntry {
                    identity: identity.clone(),
                    fetched_at: now,
                },
            );
        }
        return identity;
    }

    git_user_identity_cache()
        .lock()
        .ok()
        .and_then(|cache| {
            cache
                .get(cache_key)
                .filter(|entry| now.saturating_sub(entry.fetched_at) < GIT_USER_IDENTITY_TTL_MS)
                .map(|entry| entry.identity.clone())
        })
        .unwrap_or(GitUserIdentity {
            name: None,
            email: None,
        })
}

/// What the local arm takes from its one config read: the branch on origin
/// to compare against and the identity to mark the user's commits with.
///
/// A successful read is authoritative, an empty one included — a repo with no
/// `user.*` set has no own commits to mark, and the remembered identity is
/// replaced. A failed read (an unreadable config file, a killed child: git's
/// silent "no match" is a successful empty read, not a failure) falls back to
/// the branch's own name — the answer for a branch with no upstream — and to
/// the identity the last successful build remembered, which it leaves in
/// place.
fn local_identity_and_remote_branch(
    cache_key: &str,
    branch_name: &str,
    base_branch: &str,
    config: Result<git::BranchConfigSnapshot, git::GitError>,
) -> (String, GitUserIdentity) {
    let config = config
        .map_err(|e| log::warn!("[timeline] config read failed for {cache_key}: {e}"))
        .ok();
    let remote_branch = config
        .as_ref()
        .map(|config| config.upstream_branch_name(branch_name, base_branch))
        .unwrap_or_else(|| branch_name.to_string());
    let identity = remember_git_user_identity(
        cache_key,
        config.map(|config| GitUserIdentity {
            name: config.user_name,
            email: config.user_email,
        }),
    );
    (remote_branch, identity)
}

/// Extract the GitHub username from a noreply email address.
/// Matches both `<username>@users.noreply.github.com` and
/// `<id>+<username>@users.noreply.github.com`.
fn github_noreply_username(email: &str) -> Option<&str> {
    let local = email.strip_suffix("@users.noreply.github.com")?;
    // `<id>+<username>` form
    if let Some((_id, username)) = local.split_once('+') {
        Some(username)
    } else {
        Some(local)
    }
}

/// Check whether a commit was authored by the configured git user.
///
/// Matches on name OR email (case-insensitive). Also handles GitHub
/// noreply emails by comparing the embedded username against the local
/// user name.
fn is_commit_by_user(commit_author: &str, commit_email: &str, identity: &GitUserIdentity) -> bool {
    let has_identity = identity.name.is_some() || identity.email.is_some();
    if !has_identity {
        // When we don't know who the user is, we can't claim ownership.
        return false;
    }

    // Case-insensitive name match
    if let Some(ref name) = identity.name {
        if !commit_author.is_empty() && commit_author.eq_ignore_ascii_case(name) {
            return true;
        }
    }

    // Case-insensitive email match
    if let Some(ref email) = identity.email {
        if !commit_email.is_empty() && commit_email.eq_ignore_ascii_case(email) {
            return true;
        }
    }

    // GitHub noreply heuristic: if the commit email is a noreply, compare
    // the embedded username against the configured user name.
    if let Some(gh_username) = github_noreply_username(commit_email) {
        if let Some(ref name) = identity.name {
            if gh_username.eq_ignore_ascii_case(name) {
                return true;
            }
        }
    }

    // Reverse: if the local email is a noreply, compare its username
    // against the commit author name.
    if let Some(ref email) = identity.email {
        if let Some(gh_username) = github_noreply_username(email) {
            if !commit_author.is_empty() && commit_author.eq_ignore_ascii_case(gh_username) {
                return true;
            }
        }
    }

    false
}

/// Payload for the `git-state-updated` event emitted by `refresh_branch_git_state`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct GitStateUpdatedPayload {
    branch_id: String,
    git_state: git::BranchGitState,
}

/// A single commit on the parent branch that hasn't yet been merged into the
/// current branch — returned by `list_parent_branch_commits` for the hover
/// popover on the parent-branch capsule.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParentBranchCommit {
    pub sha: String,
    pub short_sha: String,
    pub subject: String,
    pub author: String,
    pub author_email: String,
    pub timestamp: i64,
}

fn parse_parent_commit_lines(lines: &[String]) -> Vec<ParentBranchCommit> {
    lines
        .iter()
        .filter_map(|line| git::parse_branch_commit_line(line))
        .map(|fields| ParentBranchCommit {
            sha: fields.sha.to_string(),
            short_sha: fields.short_sha.to_string(),
            subject: fields.subject.to_string(),
            author: fields.author.to_string(),
            author_email: fields.author_email.to_string(),
            // Committer time: these commits are listed on their own, never
            // interleaved with notes, so there's nothing for a rebase-stable
            // clock to line up with.
            timestamp: fields.committer_timestamp,
        })
        .collect()
}

/// Parse [`git::BRANCH_COMMIT_LOG_FORMAT`] commit lines into timeline items,
/// looking up DB metadata for session linkage.
fn parse_commit_lines(
    store: &Arc<Store>,
    branch_id: &str,
    lines: &[String],
) -> Vec<CommitTimelineItem> {
    let mut commits = Vec::new();
    for line in lines {
        if let Some(fields) = git::parse_branch_commit_line(line) {
            let sha = fields.sha.to_string();
            let our_commit = store.get_commit_by_sha(branch_id, &sha).unwrap_or(None);
            let resolved = store
                .resolve_session_status(our_commit.as_ref().and_then(|c| c.session_id.as_deref()));
            commits.push(CommitTimelineItem {
                id: our_commit.as_ref().map(|c| c.id.clone()),
                sha,
                short_sha: fields.short_sha.to_string(),
                subject: fields.subject.to_string(),
                author: fields.author.to_string(),
                author_email: fields.author_email.to_string(),
                timestamp: fields.author_timestamp,
                sort_timestamp: fields.author_timestamp,
                order: 0,
                session_id: resolved.session_id,
                session_status: resolved.status,
                completion_reason: resolved.completion_reason,
                session_error_message: resolved.error_message,
                pipeline_kind: None,
                independent_phase: resolved.independent_phase,
                session_provider: None,
                resumes_conversation: false,
                waits_on_branch: None,
                rate_limit_resets_at: resolved.rate_limit_resets_at,
                rate_limit_kind: resolved.rate_limit_kind,
                will_auto_resume: resolved.will_auto_resume,
                is_own_commit: false, // set later by build_branch_timeline
            });
        }
    }
    let len = commits.len() as i64;
    for (i, commit) in commits.iter_mut().enumerate() {
        commit.order = len - 1 - i as i64;
    }
    commits
}

/// Map local CommitInfo entries to CommitTimelineItems with DB metadata.
fn map_local_commits(
    store: &Arc<Store>,
    branch_id: &str,
    git_commits: &[git::CommitInfo],
) -> Vec<CommitTimelineItem> {
    git_commits
        .iter()
        .map(|gc| {
            let our_commit = store.get_commit_by_sha(branch_id, &gc.sha).unwrap_or(None);
            let resolved = store
                .resolve_session_status(our_commit.as_ref().and_then(|c| c.session_id.as_deref()));
            CommitTimelineItem {
                id: our_commit.as_ref().map(|c| c.id.clone()),
                sha: gc.sha.clone(),
                short_sha: gc.short_sha.clone(),
                subject: gc.subject.clone(),
                author: gc.author.clone(),
                author_email: gc.author_email.clone(),
                timestamp: gc.author_timestamp,
                sort_timestamp: gc.author_timestamp,
                order: gc.order,
                session_id: resolved.session_id,
                session_status: resolved.status,
                completion_reason: resolved.completion_reason,
                session_error_message: resolved.error_message,
                pipeline_kind: None,
                independent_phase: resolved.independent_phase,
                session_provider: None,
                resumes_conversation: false,
                waits_on_branch: None,
                rate_limit_resets_at: resolved.rate_limit_resets_at,
                rate_limit_kind: resolved.rate_limit_kind,
                will_auto_resume: resolved.will_auto_resume,
                is_own_commit: false, // set later by build_branch_timeline
            }
        })
        .collect()
}

/// Clamp commit sort keys so they never decrease in branch order.
///
/// Committer dates are naturally non-decreasing along a branch; the author
/// dates the timeline sorts on aren't — a cherry-pick keeps its original
/// author date, and an interactive rebase can reorder commits — so a commit
/// could otherwise sort above one that precedes it in `git log`. Walking
/// oldest-first with a running max pins each commit to at least its
/// predecessor's effective time, keeping the rendered order the same as git's.
///
/// Only `sort_timestamp` moves; `timestamp` keeps the real author date, which
/// is what the UI renders.
///
/// `commits` arrives in `git log` order (newest first), as both producers emit
/// it, so the walk runs in reverse.
fn clamp_commit_sort_timestamps(commits: &mut [CommitTimelineItem]) {
    clamp_timestamps_monotonic(commits.iter_mut().rev().map(|c| &mut c.sort_timestamp));
}

/// Raise each timestamp to at least its predecessor's, in iteration order.
///
/// Shared by the two timelines that interleave git commits with DB-timed items
/// and so have to sort on author date: this module's branch timeline and the
/// agent-facing branch history in `session_commands`. Callers pass their
/// timestamps in branch order, oldest first.
pub(crate) fn clamp_timestamps_monotonic<'a>(timestamps: impl Iterator<Item = &'a mut i64>) {
    let mut floor = i64::MIN;
    for timestamp in timestamps {
        floor = (*timestamp).max(floor);
        *timestamp = floor;
    }
}

/// Public wrapper for `build_branch_timeline` for use by the web server.
pub fn build_branch_timeline_public(
    store: &Arc<Store>,
    branch_id: &str,
) -> Result<BranchTimeline, String> {
    build_branch_timeline(store, branch_id)
}

/// One branch of a [`ProjectTimeline`] fan-out, labeled with its repo address
/// (`githubRepo`/`subpath`) so callers can present per-repo timelines without
/// re-joining against `list_project_repos`.
///
/// `timeline` is `None` when that branch's timeline failed to build; the
/// error string is carried instead, so one broken worktree doesn't hide the
/// rest of the project.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectBranchTimeline {
    pub branch: crate::store::Branch,
    pub github_repo: Option<String>,
    pub subpath: Option<String>,
    pub timeline: Option<BranchTimeline>,
    pub error: Option<String>,
}

/// A whole-project view: the project's notes plus every branch's timeline.
///
/// There is deliberately no project-level *merged* timeline — a branch is per
/// (project, repo) and its timeline is the unit the UI renders — so this is
/// the server-side equivalent of the frontend's one-card-per-branch fan-out,
/// added for `stagedctl timeline show <project>`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectTimeline {
    pub project_notes: Vec<crate::store::ProjectNote>,
    pub branches: Vec<ProjectBranchTimeline>,
}

pub(crate) fn build_project_timeline(
    store: &Arc<Store>,
    project_id: &str,
) -> Result<ProjectTimeline, String> {
    store
        .get_project(project_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Project not found: {project_id}"))?;

    let project_notes = store
        .list_project_notes_with_status(project_id)
        .map_err(|e| e.to_string())?;

    let branches = store
        .list_branches_for_project(project_id)
        .map_err(|e| e.to_string())?;

    // Read once for the project: every branch's state build is told its
    // place in the project's stacks from it.
    let stack_flags = ProjectStackFlags::read(store, project_id);

    let mut branch_timelines = Vec::with_capacity(branches.len());
    for branch in branches {
        let (github_repo, subpath) = branch
            .project_repo_id
            .as_deref()
            .and_then(|repo_id| store.get_project_repo(repo_id).ok().flatten())
            .map(|repo| (Some(repo.github_repo), repo.subpath))
            .unwrap_or((None, None));

        let (timeline, error) =
            match build_branch_timeline_in(store, &branch.id, Some(&stack_flags)) {
                Ok(timeline) => (Some(timeline), None),
                Err(e) => (None, Some(e)),
            };

        branch_timelines.push(ProjectBranchTimeline {
            branch,
            github_repo,
            subpath,
            timeline,
            error,
        });
    }

    Ok(ProjectTimeline {
        project_notes,
        branches: branch_timelines,
    })
}

/// Fan out [`get_branch_timeline`] over every branch of a project, plus the
/// project's notes, in one call.
#[tauri::command(rename_all = "camelCase")]
pub async fn get_project_timeline(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    project_id: String,
) -> Result<ProjectTimeline, String> {
    let store = crate::get_store(&store)?;

    tauri::async_runtime::spawn_blocking(move || build_project_timeline(&store, &project_id))
        .await
        .map_err(|e| format!("Project timeline task failed: {e}"))?
}

fn build_branch_timeline(store: &Arc<Store>, branch_id: &str) -> Result<BranchTimeline, String> {
    build_branch_timeline_in(store, branch_id, None)
}

/// [`build_branch_timeline`] with the project's stacks already read, for a
/// caller that builds every branch of one project. `None` reads them for
/// this branch.
fn build_branch_timeline_in(
    store: &Arc<Store>,
    branch_id: &str,
    project_stack_flags: Option<&ProjectStackFlags>,
) -> Result<BranchTimeline, String> {
    // Get the branch and its workdir for git operations
    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;

    // The branch's place in its project's stacks, for the state's stack
    // flags. Read only by an arm that builds a state.
    let stack_inputs = || match project_stack_flags {
        Some(project) => project.inputs_for(branch_id),
        None => branch_stack_flags_inputs(store, &branch),
    };

    let workdir = store
        .get_workdir_for_branch(branch_id)
        .map_err(|e| e.to_string())?;

    let mut git_state = None;
    let mut identity = GitUserIdentity {
        name: None,
        email: None,
    };

    // Get commits from git (the source of truth for commit data)
    let mut commits = Vec::new();
    if let Some(ref ws_name) = branch.workspace_name {
        let repo_subpath = branches::resolve_branch_workspace_subpath(store, &branch)?;
        let cache_key = remote_git_state_cache_key(
            ws_name,
            repo_subpath.as_deref(),
            &branch.branch_name,
            &branch.base_branch,
        );
        let resolved_path = resolve_repo_path(ws_name, repo_subpath.as_deref())?;

        // One workspace exec for everything: git state, identity and the
        // commit log. Each exec costs seconds of transport, so this is the
        // whole cost of a remote timeline.
        //
        // Foreground: skip untracked enumeration so first paint isn't blocked
        // by a recursive working-tree walk on huge monorepos. The background
        // refresh re-runs with `Full` and emits the corrected counts via
        // `git-state-updated`.
        let stack = stack_inputs();
        let snapshot = git::compute_branch_git_snapshot_batched(
            &cache_key,
            |script, args| {
                branches::run_workspace_shell(ws_name, script, args).map_err(|e| e.to_string())
            },
            git::BatchedGitStateQuery {
                repo_path: &resolved_path,
                branch_name: &branch.branch_name,
                base_branch: &branch.base_branch,
                fetch_mode: git::FetchMode::Never,
                worktree_scope: git::WorktreeStatusScope::Indexed,
                stack: stack.query(),
            },
        );
        git_state = Some(snapshot.state);
        identity = remember_git_user_identity(
            &format!("remote:{ws_name}:{}", repo_subpath.as_deref().unwrap_or("")),
            // The script ran: its identity lines are the answer, even when
            // they are empty.
            snapshot.commit_lines.is_ok().then_some(GitUserIdentity {
                name: snapshot.user_name,
                email: snapshot.user_email,
            }),
        );
        let lines = snapshot
            .commit_lines
            .map_err(|e| format!("Failed to load commits from workspace: {e}"))?;
        commits = parse_commit_lines(store, branch_id, &lines);
    } else if let Some(ref wd) = workdir {
        // Local branch: fetch commits from the local worktree
        let worktree_path = Path::new(&wd.path);
        if worktree_path.exists() {
            let base_ref = git::origin_ref_for_branch(&branch.base_branch);

            // One `git config` read covers the branch's upstream entries and
            // the user identity; `local_identity_and_remote_branch` says what
            // a failed read falls back to.
            let (remote_branch, read_identity) = local_identity_and_remote_branch(
                &format!("local:{}", wd.path),
                &branch.branch_name,
                &branch.base_branch,
                git::read_branch_config_snapshot(worktree_path, &branch.branch_name),
            );
            identity = read_identity;

            // Foreground: `Indexed` skips the untracked-file walk and lite-env
            // skips the per-project `$SHELL -ils` capture. A captured-env
            // warm-up still fires in the background so the next non-foreground
            // op (refresh, pull, discard) finds a ready snapshot.
            //
            // The commit log runs inside the state build: it starts at the
            // fork point the build already found for `commitsSinceFork`, and
            // overlaps the build's own counts instead of following them.
            let stack = stack_inputs();
            let (state, git_commits) = git::compute_local_branch_git_state_with(
                worktree_path,
                git::BranchGitStateQuery {
                    branch_name: &branch.branch_name,
                    remote_branch: &remote_branch,
                    base_branch: &branch.base_branch,
                    fetch_mode: git::FetchMode::Never,
                    worktree_scope: git::WorktreeStatusScope::Indexed,
                    stack: stack.query(),
                },
                git::EnvSource::Lite,
                |merge_base| git::get_commits_since_base(worktree_path, &base_ref, merge_base),
            );
            git_state = Some(state);

            if let Ok(Some(project)) = store.get_project(&branch.project_id) {
                let session_working_dir = branches::local_branch_session_working_dir(
                    store,
                    &project,
                    &branch,
                    worktree_path,
                );
                // The state build's `run_smart` already warms the worktree
                // root's env, which a session subdirectory shares unless it
                // has an env root of its own.
                let cache = crate::session_runner::shell_env_cache();
                if cache.env_key(&session_working_dir) != cache.env_key(worktree_path) {
                    git::prewarm_shell_env(&session_working_dir);
                }
            }

            let git_commits = git_commits.map_err(|e| {
                format!("Failed to get commits since base for branch {branch_id}: {e:?}")
            })?;
            commits = map_local_commits(store, branch_id, &git_commits);
        }
    }

    clamp_commit_sort_timestamps(&mut commits);

    // Mark commits authored by the current user
    for commit in &mut commits {
        if !commit.sha.is_empty() {
            commit.is_own_commit =
                is_commit_by_user(&commit.author, &commit.author_email, &identity);
        }
    }

    // Also include pending commits (sha = None, i.e. session in progress)
    let db_commits = store
        .list_commits_for_branch(branch_id)
        .map_err(|e| e.to_string())?;
    for dc in db_commits {
        if dc.sha.is_none() {
            let resolved = store.resolve_session_status(dc.session_id.as_deref());
            let session = resolved
                .session_id
                .as_deref()
                .and_then(|sid| store.get_session(sid).ok().flatten());
            // A queued row with a conversation is one launch resume put back
            // on the queue: when its turn comes it carries on in the
            // branch's worktree, where a fresh row starts from its prompt.
            let resumes_conversation = session.as_ref().is_some_and(|session| {
                session.status == crate::store::SessionStatus::Queued
                    && matches!(
                        crate::session_commands::queued_start_kind(session),
                        crate::session_commands::QueuedStartKind::Resume { .. }
                    )
            });

            let waits_on_branch = session.as_ref().and_then(|session| {
                crate::pipeline_dependency::waits_on_branch(store, branch_id, session)
            });

            commits.push(CommitTimelineItem {
                id: Some(dc.id.clone()),
                sha: String::new(),
                short_sha: String::new(),
                subject: crate::store::pending_commit_subject(
                    resolved.acp_title.as_deref(),
                    session.as_ref().map(|s| s.prompt.as_str()),
                ),
                author: String::new(),
                author_email: String::new(),
                timestamp: dc.created_at / 1000,
                sort_timestamp: dc.created_at / 1000,
                order: 0,
                session_id: resolved.session_id,
                session_status: resolved.status,
                completion_reason: resolved.completion_reason,
                session_error_message: resolved.error_message,
                pipeline_kind: session.and_then(|s| s.pipeline).and_then(|p| p.kind),
                independent_phase: resolved.independent_phase,
                session_provider: resolved.provider,
                resumes_conversation,
                waits_on_branch,
                rate_limit_resets_at: resolved.rate_limit_resets_at,
                rate_limit_kind: resolved.rate_limit_kind,
                will_auto_resume: resolved.will_auto_resume,
                is_own_commit: true, // pending commits are always the current user's
            });
        }
    }

    let visible_shas: HashSet<&str> = commits
        .iter()
        .filter(|c| !c.sha.is_empty())
        .map(|c| c.sha.as_str())
        .collect();

    // Get notes
    let db_notes = store
        .list_notes_for_branch(branch_id)
        .map_err(|e| e.to_string())?;
    let notes: Vec<NoteTimelineItem> = db_notes
        .into_iter()
        .map(|n| {
            let resolved = store.resolve_session_status(n.session_id.as_deref());
            // Best-effort, like the status above: a lookup miss leaves the chat
            // button in its plain state rather than failing the timeline.
            let (last_chat_message_at, chat_read_at) = n
                .session_id
                .as_deref()
                .and_then(|session_id| store.session_chat_activity(session_id).ok())
                .unwrap_or_default();
            // Session titles are temporary labels and may contain the full prompt.
            // Keep the stored document title, including when a session resumes.
            let is_polling_for_note = crate::session_runner::note_recovery_is_pending(
                resolved.completion_reason.as_deref(),
                resolved.error_message.as_deref(),
            );
            NoteTimelineItem {
                id: n.id,
                title: n.title,
                content: n.content,
                session_id: resolved.session_id,
                session_status: resolved.status,
                completion_reason: resolved.completion_reason,
                session_error_message: resolved.error_message,
                rate_limit_resets_at: resolved.rate_limit_resets_at,
                rate_limit_kind: resolved.rate_limit_kind,
                will_auto_resume: resolved.will_auto_resume,
                is_polling_for_note,
                created_at: n.created_at,
                updated_at: n.updated_at,
                completed_at: n.completed_at,
                suggested_next_commit_step: n.suggested_next_commit_step,
                suggested_next_note_step: n.suggested_next_note_step,
                subtype: n.subtype,
                last_chat_message_at,
                chat_read_at,
                read_at: n.read_at,
            }
        })
        .collect();

    let db_reviews = store
        .list_reviews_for_branch(branch_id)
        .map_err(|e| e.to_string())?;
    let reviews: Vec<ReviewTimelineItem> = db_reviews
        .into_iter()
        .filter(|r| review_is_visible_in_timeline(r, |sha| visible_shas.contains(sha)))
        .map(|r| {
            let resolved = store.resolve_session_status(r.session_id.as_deref());
            let counts = review_comment_counts(&r);
            // Untitled running reviews would otherwise render a static
            // placeholder; surface the agent-pushed ACP title instead. A
            // stored title always wins. Shared with the child-session badges
            // so both name an in-flight review identically.
            let title = crate::store::review_title(
                r.title,
                resolved.status.as_deref(),
                resolved.acp_title.as_deref(),
            );
            ReviewTimelineItem {
                id: r.id,
                commit_sha: r.commit_sha,
                scope: r.scope.as_str().to_string(),
                session_id: resolved.session_id,
                session_status: resolved.status,
                session_provider: resolved.provider,
                completion_reason: resolved.completion_reason,
                session_error_message: resolved.error_message,
                rate_limit_resets_at: resolved.rate_limit_resets_at,
                rate_limit_kind: resolved.rate_limit_kind,
                will_auto_resume: resolved.will_auto_resume,
                title,
                comment_count: counts.comments,
                annotation_count: counts.annotations,
                warning_count: counts.warnings,
                created_at: r.created_at,
                updated_at: r.updated_at,
                completed_at: r.completed_at,
            }
        })
        .collect();

    // Get images
    let db_images = store
        .list_images_for_branch(branch_id)
        .map_err(|e| e.to_string())?;
    let images: Vec<ImageTimelineItem> = db_images
        .into_iter()
        .map(|img| {
            let resolved = store.resolve_session_status(img.session_id.as_deref());
            ImageTimelineItem {
                id: img.id,
                filename: img.filename,
                mime_type: img.mime_type,
                size_bytes: img.size_bytes,
                session_id: resolved.session_id,
                session_status: resolved.status,
                completion_reason: resolved.completion_reason,
                rate_limit_resets_at: resolved.rate_limit_resets_at,
                rate_limit_kind: resolved.rate_limit_kind,
                created_at: img.created_at,
            }
        })
        .collect();

    Ok(BranchTimeline {
        commits,
        notes,
        reviews,
        images,
        git_state,
        independent_implement_cap: crate::session_commands::INDEPENDENT_IMPLEMENT_CAP,
    })
}

fn resolve_repo_path(ws_name: &str, repo_subpath: Option<&str>) -> Result<String, String> {
    match repo_subpath.map(str::trim).filter(|s| !s.is_empty()) {
        Some(subpath) => {
            branches::resolve_workspace_repo_path(ws_name, subpath).map_err(|e| e.to_string())
        }
        None => Ok(".".to_string()),
    }
}

fn remote_git_state_cache_key(
    workspace_name: &str,
    repo_subpath: Option<&str>,
    branch_name: &str,
    base_branch: &str,
) -> String {
    format!(
        "remote:{workspace_name}:{}:{branch_name}:{base_branch}",
        repo_subpath.unwrap_or("")
    )
}

/// Per-type counts of a review's active comments, as shown on the branch card.
struct ReviewCommentCounts {
    /// Non-`information` comments (`Comment::is_visible`).
    comments: usize,
    /// `information` comments, rendered as hold-to-reveal annotations.
    annotations: usize,
    /// Subset of `comments` typed `warning`.
    warnings: usize,
}

fn review_comment_counts(review: &Review) -> ReviewCommentCounts {
    let visible = || review.comments.iter().filter(|c| c.is_visible());
    ReviewCommentCounts {
        comments: visible().count(),
        annotations: review
            .comments
            .iter()
            .filter(|c| c.deleted_at.is_none())
            .filter(|c| matches!(c.comment_type, Some(CommentType::Information)))
            .count(),
        warnings: visible()
            .filter(|c| matches!(c.comment_type, Some(CommentType::Warning)))
            .count(),
    }
}

/// Whether a review should be shown in a branch's timeline.
///
/// A review is hidden once its originating commit is no longer on the branch
/// (e.g. rebased or squashed away), unless the user has commented on it. This
/// rule is shared between the branch card timeline and the session-context
/// branch history (see `session_commands::review_timeline_entries`) so the two
/// can't drift apart.
pub(crate) fn review_is_visible_in_timeline(
    review: &Review,
    sha_is_visible: impl Fn(&str) -> bool,
) -> bool {
    review.commit_sha.is_empty()
        || sha_is_visible(review.commit_sha.as_str())
        || review
            .comments
            .iter()
            .any(|comment| comment.author == CommentAuthor::User)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn get_branch_timeline(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
) -> Result<BranchTimeline, String> {
    let store = crate::get_store(&store)?;

    tauri::async_runtime::spawn_blocking(move || build_branch_timeline(&store, &branch_id))
        .await
        .map_err(|e| format!("Timeline task failed: {e}"))?
}

/// Run a `git fetch` + git state recomputation for a branch, then emit
/// a `git-state-updated` event so the frontend can merge the fresh state
/// into the existing timeline. Defaults to TTL-gated fetching; pass
/// `force = true` to bypass the TTL (e.g. right after a successful push,
/// where the caller knows the remote has moved).
#[tauri::command(rename_all = "camelCase")]
pub async fn refresh_branch_git_state(
    app: tauri::AppHandle,
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
    force: Option<bool>,
) -> Result<(), String> {
    let store = crate::get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        refresh_branch_git_state_impl(&app, &store, &branch_id, force)
    })
    .await
    .map_err(|e| format!("Git state refresh task failed: {e}"))?
}

/// Synchronous body of [`refresh_branch_git_state`], shared verbatim with the
/// web-mode `dispatch()` arm. Callers run it inside `spawn_blocking`.
pub(crate) fn refresh_branch_git_state_impl(
    app: &tauri::AppHandle,
    store: &Arc<Store>,
    branch_id: &str,
    force: Option<bool>,
) -> Result<(), String> {
    let fetch_mode = if force.unwrap_or(false) {
        git::FetchMode::Force
    } else {
        git::FetchMode::Ttl
    };

    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;

    let workdir = store
        .get_workdir_for_branch(branch_id)
        .map_err(|e| e.to_string())?;

    let git_state = if let Some(ref ws_name) = branch.workspace_name {
        let repo_subpath = branches::resolve_branch_workspace_subpath(store, &branch)?;
        let cache_key = remote_git_state_cache_key(
            ws_name,
            repo_subpath.as_deref(),
            &branch.branch_name,
            &branch.base_branch,
        );
        let resolved_path = resolve_repo_path(ws_name, repo_subpath.as_deref())?;

        let stack = branch_stack_flags_inputs(store, &branch);
        Some(git::compute_branch_git_state_batched_with(
            &cache_key,
            |script, args| {
                branches::run_workspace_shell(ws_name, script, args).map_err(|e| e.to_string())
            },
            git::BatchedGitStateQuery {
                repo_path: &resolved_path,
                branch_name: &branch.branch_name,
                base_branch: &branch.base_branch,
                fetch_mode,
                worktree_scope: git::WorktreeStatusScope::Full,
                stack: stack.query(),
            },
        ))
    } else if let Some(ref wd) = workdir {
        let worktree_path = Path::new(&wd.path);
        if worktree_path.exists() {
            // Display only, so the reads don't sit out a cold capture. If one
            // the inherited env may have got wrong makes the build decline,
            // the card keeps the state it has; if one ran without the
            // captured env and succeeded, the card shows that state for now.
            // Either way a follow-up refresh queued on the capture puts the
            // real state there once it lands (see `git_state_follow_up`). The
            // pull, reset and discard builds keep the unbounded wait, because
            // they guard a mutation that waits for the capture anyway.
            let stack = branch_stack_flags_inputs(store, &branch);
            let build = git::compute_local_branch_git_state_bounded(
                worktree_path,
                &branch.branch_name,
                &git::upstream_branch_name(worktree_path, &branch.branch_name, &branch.base_branch),
                &branch.base_branch,
                fetch_mode,
                git::WorktreeStatusScope::Full,
                stack.query(),
            );
            git_state_follow_up::settle_bounded_build(branch_id, build, || {
                git_state_follow_up::refresh_after_capture(app, store, worktree_path, branch_id)
            })
        } else {
            None
        }
    } else {
        None
    };

    if let Some(state) = git_state {
        crate::web_server::emit_to_all(
            app,
            "git-state-updated",
            GitStateUpdatedPayload {
                branch_id: branch_id.to_string(),
                git_state: state,
            },
        );
    }
    Ok(())
}

/// Return the commits on the parent branch that aren't yet in this branch's
/// ancestry — i.e. the same `merge-base(HEAD, origin/{base})..origin/{base}`
/// range that `commitsSinceFork` counts. Read-only against locally cached
/// refs; the count's own fetch round-trip is what keeps `origin/{base}`
/// current.
#[tauri::command(rename_all = "camelCase")]
pub async fn list_parent_branch_commits(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
) -> Result<Vec<ParentBranchCommit>, String> {
    let store = crate::get_store(&store)?;

    tauri::async_runtime::spawn_blocking(move || {
        list_parent_branch_commits_impl(&store, &branch_id)
    })
    .await
    .map_err(|e| format!("List parent branch commits task failed: {e}"))?
}

/// Synchronous body of [`list_parent_branch_commits`], shared verbatim with the
/// web-mode `dispatch()` arm. Callers run it inside `spawn_blocking`.
pub(crate) fn list_parent_branch_commits_impl(
    store: &Arc<Store>,
    branch_id: &str,
) -> Result<Vec<ParentBranchCommit>, String> {
    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;

    let base_ref = git::origin_ref_for_branch(&branch.base_branch);
    let format_arg = git::BRANCH_COMMIT_LOG_FORMAT;

    if let Some(ref ws_name) = branch.workspace_name {
        let repo_subpath = branches::resolve_branch_workspace_subpath(store, &branch)?;
        let range = match branches::run_workspace_git(
            ws_name,
            repo_subpath.as_deref(),
            &["merge-base", &base_ref, "HEAD"],
        ) {
            Ok(mb_output) => format!("{}..{base_ref}", mb_output.trim()),
            Err(_) => base_ref.clone(),
        };
        let output = match branches::run_workspace_git(
            ws_name,
            repo_subpath.as_deref(),
            &["log", "--max-count=26", format_arg, &range],
        ) {
            Ok(o) => o,
            Err(_) => return Ok(Vec::new()),
        };
        let lines: Vec<String> = output
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.to_string())
            .collect();
        return Ok(parse_parent_commit_lines(&lines));
    }

    let workdir = store
        .get_workdir_for_branch(branch_id)
        .map_err(|e| e.to_string())?;
    let Some(wd) = workdir else {
        return Ok(Vec::new());
    };
    let worktree_path = Path::new(&wd.path);
    if !worktree_path.exists() {
        return Ok(Vec::new());
    }

    let range = match git::cli_run_smart(worktree_path, &["merge-base", &base_ref, "HEAD"]) {
        Ok(mb_output) => format!("{}..{base_ref}", mb_output.trim()),
        Err(_) => base_ref.clone(),
    };
    let output = match git::cli_run_smart(
        worktree_path,
        &["log", "--max-count=26", format_arg, &range],
    ) {
        Ok(o) => o,
        Err(_) => return Ok(Vec::new()),
    };
    let lines: Vec<String> = output
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect();
    Ok(parse_parent_commit_lines(&lines))
}

/// Fast-forward the branch to its upstream, right now.
///
/// The immediate half of `prs::commands::pull_or_queue_branch`, which owns the decision
/// between pulling now and queueing behind in-flight branch sessions. Callers run
/// this inside `spawn_blocking`.
pub(crate) fn pull_branch_ff_only_impl(store: &Arc<Store>, branch_id: &str) -> Result<(), String> {
    crate::project_transfer::ensure_branch_not_transferring(branch_id)?;
    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;

    if let Some(ref ws_name) = branch.workspace_name {
        let repo_subpath = branches::resolve_branch_workspace_subpath(store, &branch)?;
        let resolved_path = resolve_repo_path(ws_name, repo_subpath.as_deref())?;
        let cache_key = remote_git_state_cache_key(
            ws_name,
            repo_subpath.as_deref(),
            &branch.branch_name,
            &branch.base_branch,
        );
        let state = git::compute_branch_git_state_batched(
            &cache_key,
            |script, args| {
                branches::run_workspace_shell(ws_name, script, args).map_err(|e| e.to_string())
            },
            &resolved_path,
            &branch.branch_name,
            &branch.base_branch,
            git::FetchMode::Force,
            git::WorktreeStatusScope::Full,
        );
        git::ensure_fast_forward_pullable(&state)?;
        // Tracked: a fast-forward rewrites the worktree, and a merge killed at
        // the transient 60 s limit leaves it half-updated with `index.lock`.
        branches::run_workspace_git_with_mode(
            ws_name,
            repo_subpath.as_deref(),
            ExecMode::Tracked,
            &["merge", "--ff-only", &state.upstream.r#ref],
        )
        .map_err(|e| e.to_string())?;
        return Ok(());
    }

    let workdir = store
        .get_workdir_for_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("No worktree for branch: {branch_id}"))?;
    let worktree = Path::new(&workdir.path);
    let state = git::compute_local_branch_git_state(
        worktree,
        &branch.branch_name,
        &git::upstream_branch_name(worktree, &branch.branch_name, &branch.base_branch),
        &branch.base_branch,
        git::FetchMode::Force,
        git::WorktreeStatusScope::Full,
        git::EnvSource::Captured,
    );
    git::ensure_fast_forward_pullable(&state)?;
    git::fast_forward_to_ref(worktree, &state.upstream.r#ref).map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeChangesPreview {
    revert_paths: Vec<String>,
    remove_paths: Vec<String>,
    conflicted_paths: Vec<String>,
}

fn preview_from_change_paths(paths: git::WorktreeChangePaths) -> WorktreeChangesPreview {
    WorktreeChangesPreview {
        revert_paths: paths.revert_paths,
        remove_paths: paths.remove_paths,
        conflicted_paths: paths.conflicted_paths,
    }
}

fn ensure_preview_matches(
    changes: &git::WorktreeChangePaths,
    expected: Option<&WorktreeChangesPreview>,
) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let actual = preview_from_change_paths(changes.clone());
    if &actual == expected {
        Ok(())
    } else {
        Err("Worktree changes changed; review the discard preview again".to_string())
    }
}

fn ensure_worktree_discardable(state: &git::BranchGitState) -> Result<(), String> {
    if state.detached_head {
        return Err("Cannot discard changes while HEAD is detached".to_string());
    }
    if !state.expected_branch_matches {
        let current = state
            .current_branch
            .as_deref()
            .unwrap_or("an unknown branch");
        return Err(format!(
            "Cannot discard changes while checked out on {current}"
        ));
    }
    if state.worktree.conflicted > 0 {
        return Err("Resolve merge conflicts before discarding changes".to_string());
    }
    Ok(())
}

fn ensure_reset_to_remote_allowed(state: &git::BranchGitState) -> Result<(), String> {
    if state.detached_head {
        return Err("Cannot reset while HEAD is detached".to_string());
    }
    if !state.expected_branch_matches {
        let current = state
            .current_branch
            .as_deref()
            .unwrap_or("an unknown branch");
        return Err(format!("Cannot reset while checked out on {current}"));
    }
    if state.fetch.status == git::FetchStatus::Failed {
        let detail = state
            .fetch
            .error
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("latest origin state could not be fetched");
        return Err(format!("Cannot reset to origin: {detail}"));
    }
    if !state.upstream.exists {
        return Err(format!(
            "Cannot reset because {} does not exist",
            state.upstream.r#ref
        ));
    }
    if state.upstream.relation != git::UpstreamRelation::Diverged {
        return Err(
            "Reset to Origin is only available when the branch has diverged from origin"
                .to_string(),
        );
    }
    Ok(())
}

pub(crate) fn reset_branch_to_remote_impl(
    store: &Arc<Store>,
    branch_id: &str,
) -> Result<(), String> {
    // Reset runs outside the session queue, so this marker is what lets the
    // forced-start gate refuse "Start now" — from any connected client, not
    // just the one whose flags withheld the menu item — while HEAD is moving.
    // Acquired here rather than in the entry points so the Tauri command and
    // the web-server arm are covered alike, and RAII so every refusal below
    // clears it.
    let _worktree_operation =
        crate::session_commands::BranchWorktreeOperationGuard::acquire(branch_id);
    crate::project_transfer::ensure_branch_not_transferring(branch_id)?;

    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;

    if let Some(ref ws_name) = branch.workspace_name {
        let repo_subpath = branches::resolve_branch_workspace_subpath(store, &branch)?;
        let resolved_path = resolve_repo_path(ws_name, repo_subpath.as_deref())?;
        let cache_key = remote_git_state_cache_key(
            ws_name,
            repo_subpath.as_deref(),
            &branch.branch_name,
            &branch.base_branch,
        );
        let state = git::compute_branch_git_state_batched(
            &cache_key,
            |script, args| {
                branches::run_workspace_shell(ws_name, script, args).map_err(|e| e.to_string())
            },
            &resolved_path,
            &branch.branch_name,
            &branch.base_branch,
            git::FetchMode::Force,
            git::WorktreeStatusScope::Full,
        );
        ensure_reset_to_remote_allowed(&state)?;
        // Tracked: both rewrite the worktree (see `run_workspace_git`).
        branches::run_workspace_git_with_mode(
            ws_name,
            repo_subpath.as_deref(),
            ExecMode::Tracked,
            &["reset", "--hard", &state.upstream.r#ref],
        )
        .map_err(|e| e.to_string())?;
        branches::run_workspace_git_with_mode(
            ws_name,
            repo_subpath.as_deref(),
            ExecMode::Tracked,
            &["clean", "-fd"],
        )
        .map_err(|e| e.to_string())?;
        return Ok(());
    }

    let workdir = store
        .get_workdir_for_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("No worktree for branch: {branch_id}"))?;
    let worktree = Path::new(&workdir.path);
    let state = git::compute_local_branch_git_state(
        worktree,
        &branch.branch_name,
        &git::upstream_branch_name(worktree, &branch.branch_name, &branch.base_branch),
        &branch.base_branch,
        git::FetchMode::Force,
        git::WorktreeStatusScope::Full,
        git::EnvSource::Captured,
    );
    ensure_reset_to_remote_allowed(&state)?;
    git::cli_run(worktree, &["reset", "--hard", &state.upstream.r#ref])
        .map_err(|e| e.to_string())?;
    git::cli_run(worktree, &["clean", "-fd"]).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command(rename_all = "camelCase")]
pub async fn reset_branch_to_remote(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
) -> Result<(), String> {
    let store = crate::get_store(&store)?;

    tauri::async_runtime::spawn_blocking(move || reset_branch_to_remote_impl(&store, &branch_id))
        .await
        .map_err(|e| format!("Reset task failed: {e}"))?
}

fn remote_worktree_change_paths(
    workspace_name: &str,
    repo_subpath: Option<&str>,
) -> Result<git::WorktreeChangePaths, String> {
    let output = branches::run_workspace_git(
        workspace_name,
        repo_subpath,
        &["status", "--porcelain=1", "-z", "--untracked-files=all"],
    )
    .map_err(|e| e.to_string())?;
    Ok(git::parse_worktree_status_paths(&output))
}

fn discard_remote_worktree_changes(
    workspace_name: &str,
    repo_subpath: Option<&str>,
    changes: &git::WorktreeChangePaths,
) -> Result<(), String> {
    // Tracked: both rewrite the worktree (see `run_workspace_git`).
    if changes.reset_required {
        branches::run_workspace_git_with_mode(
            workspace_name,
            repo_subpath,
            ExecMode::Tracked,
            &["reset", "--hard", "HEAD"],
        )
        .map_err(|e| e.to_string())?;
    }

    if !changes.remove_paths.is_empty() {
        let pathspecs = changes
            .remove_paths
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect::<Vec<_>>();
        let mut args = vec!["clean", "-fd", "--"];
        args.extend(pathspecs.iter().map(String::as_str));
        branches::run_workspace_git_with_mode(
            workspace_name,
            repo_subpath,
            ExecMode::Tracked,
            &args,
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(())
}

#[tauri::command(rename_all = "camelCase")]
pub async fn get_worktree_changes_preview(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
) -> Result<WorktreeChangesPreview, String> {
    let store = crate::get_store(&store)?;

    tauri::async_runtime::spawn_blocking(move || {
        get_worktree_changes_preview_impl(&store, &branch_id)
    })
    .await
    .map_err(|e| format!("Worktree preview task failed: {e}"))?
}

/// Synchronous body of [`get_worktree_changes_preview`], shared verbatim with
/// the web-mode `dispatch()` arm. Callers run it inside `spawn_blocking`.
pub(crate) fn get_worktree_changes_preview_impl(
    store: &Arc<Store>,
    branch_id: &str,
) -> Result<WorktreeChangesPreview, String> {
    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;

    if let Some(ref ws_name) = branch.workspace_name {
        let repo_subpath = branches::resolve_branch_workspace_subpath(store, &branch)?;
        return remote_worktree_change_paths(ws_name, repo_subpath.as_deref())
            .map(preview_from_change_paths);
    }

    let workdir = store
        .get_workdir_for_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("No worktree for branch: {branch_id}"))?;
    let paths =
        git::list_worktree_change_paths(Path::new(&workdir.path)).map_err(|e| e.to_string())?;
    Ok(preview_from_change_paths(paths))
}

#[tauri::command(rename_all = "camelCase")]
pub async fn discard_worktree_changes(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
    expected_preview: Option<WorktreeChangesPreview>,
) -> Result<(), String> {
    let store = crate::get_store(&store)?;

    tauri::async_runtime::spawn_blocking(move || {
        discard_worktree_changes_impl(&store, &branch_id, expected_preview)
    })
    .await
    .map_err(|e| format!("Discard task failed: {e}"))?
}

/// Synchronous body of [`discard_worktree_changes`], shared verbatim with the
/// web-mode `dispatch()` arm. Callers run it inside `spawn_blocking`.
pub(crate) fn discard_worktree_changes_impl(
    store: &Arc<Store>,
    branch_id: &str,
    expected_preview: Option<WorktreeChangesPreview>,
) -> Result<(), String> {
    // Same cross-client marker as `reset_branch_to_remote_impl`: discard also
    // rewrites the tree outside the session queue.
    let _worktree_operation =
        crate::session_commands::BranchWorktreeOperationGuard::acquire(branch_id);
    crate::project_transfer::ensure_branch_not_transferring(branch_id)?;

    let branch = store
        .get_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Branch not found: {branch_id}"))?;

    if let Some(ref ws_name) = branch.workspace_name {
        let repo_subpath = branches::resolve_branch_workspace_subpath(store, &branch)?;
        let resolved_path = resolve_repo_path(ws_name, repo_subpath.as_deref())?;
        let cache_key = remote_git_state_cache_key(
            ws_name,
            repo_subpath.as_deref(),
            &branch.branch_name,
            &branch.base_branch,
        );
        let state = git::compute_branch_git_state_batched(
            &cache_key,
            |script, args| {
                branches::run_workspace_shell(ws_name, script, args).map_err(|e| e.to_string())
            },
            &resolved_path,
            &branch.branch_name,
            &branch.base_branch,
            git::FetchMode::Never,
            git::WorktreeStatusScope::Full,
        );
        ensure_worktree_discardable(&state)?;
        let changes = remote_worktree_change_paths(ws_name, repo_subpath.as_deref())?;
        ensure_preview_matches(&changes, expected_preview.as_ref())?;
        if changes.is_empty() {
            return Ok(());
        }
        if !changes.conflicted_paths.is_empty() {
            return Err("Resolve merge conflicts before discarding changes".to_string());
        }
        return discard_remote_worktree_changes(ws_name, repo_subpath.as_deref(), &changes);
    }

    let workdir = store
        .get_workdir_for_branch(branch_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("No worktree for branch: {branch_id}"))?;
    let worktree = Path::new(&workdir.path);
    let state = git::compute_local_branch_git_state(
        worktree,
        &branch.branch_name,
        &git::upstream_branch_name(worktree, &branch.branch_name, &branch.base_branch),
        &branch.base_branch,
        git::FetchMode::Never,
        git::WorktreeStatusScope::Full,
        git::EnvSource::Captured,
    );
    ensure_worktree_discardable(&state)?;
    let changes = git::list_worktree_change_paths(worktree).map_err(|e| e.to_string())?;
    ensure_preview_matches(&changes, expected_preview.as_ref())?;
    if changes.is_empty() {
        return Ok(());
    }
    if !changes.conflicted_paths.is_empty() {
        return Err("Resolve merge conflicts before discarding changes".to_string());
    }
    git::discard_worktree_changes(worktree, &changes).map_err(|e| e.to_string())?;
    Ok(())
}

/// Cancel and delete any reviews (auto or manual) created at or after a commit's
/// `created_at` timestamp.  If a review has an active session, the session is
/// cancelled via the registry and then deleted.
///
/// That timestamp is when the commit's session started, which stands in for
/// when the commit landed: a serial session holds its branch from one to the
/// other, so no review of anything else falls in between. The commit of an
/// independent session is the exception; see
/// [`commit_delete::reviewed_after_landing`].
pub(crate) fn cleanup_reviews_after_commit(
    store: &Arc<Store>,
    registry: &session_runner::SessionRegistry,
    commit: &crate::store::models::Commit,
) {
    // Only clean up reviews for commits that actually landed (have a SHA).
    // Pending/failed commits without a SHA never produced a reviewable diff.
    let Some(sha) = commit.sha.as_deref() else {
        return;
    };

    let reviews = match store.find_reviews_created_since(&commit.branch_id, commit.created_at) {
        Ok(r) => r,
        Err(_) => return,
    };
    let landed_in_parallel = commit_delete::commit_of_independent_session(store, commit);
    for review in reviews {
        if landed_in_parallel && !commit_delete::reviewed_after_landing(&review, commit, sha) {
            continue;
        }
        if let Some(ref sid) = review.session_id {
            registry.cancel(sid);
            let _ = store.delete_session(sid);
        }
        let _ = store.delete_review(&review.id);
    }
}

/// Delete a review and all its comments, optionally deleting its linked session.
///
/// Runs [`delete_review_impl`] on the blocking pool. Deleting the session
/// with it cascades to every message of that session, so as a synchronous
/// command it held the main thread, and so the window, for that delete.
///
/// As for every command in `OFFLOADED_COMMANDS`, only the store handle
/// lookup may run inline: an `async fn` command runs on a runtime worker,
/// where a store lock wait would stall timers and event sockets instead.
#[tauri::command(rename_all = "camelCase")]
pub async fn delete_review(
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    app_handle: tauri::AppHandle,
    review_id: String,
    delete_session: Option<bool>,
) -> Result<(), String> {
    let store = crate::get_store(&store)?;
    tauri::async_runtime::spawn_blocking(move || {
        delete_review_impl(
            &store,
            &app_handle,
            &review_id,
            delete_session.unwrap_or(false),
        )
    })
    .await
    .map_err(|e| format!("delete_review task failed: {e}"))?
}

/// The body of [`delete_review`], shared with the web dispatcher's arm. Kicks
/// the branch afterwards for the reason given on
/// [`crate::note_commands::delete_note_impl`].
pub(crate) fn delete_review_impl<R: tauri::Runtime>(
    store: &Arc<Store>,
    app_handle: &tauri::AppHandle<R>,
    review_id: &str,
    delete_session: bool,
) -> Result<(), String> {
    let review = store
        .get_review(review_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Review not found: {review_id}"))?;

    store.delete_review(review_id).map_err(|e| e.to_string())?;

    // As in `delete_note_impl`: a kept session is cancelled if queued, a
    // failed delete is reported, and the branch is kicked either way.
    let session_outcome = match review.session_id.as_deref() {
        Some(sid) if delete_session => store
            .delete_session(sid)
            .map_err(|e| format!("Failed to delete session {sid} of review {review_id}: {e}")),
        Some(sid) => crate::session_commands::cancel_queued_session_of_deleted_artifact(
            store, app_handle, sid,
        ),
        None => Ok(()),
    };
    crate::session_queue::kick(
        app_handle,
        &review.branch_id,
        crate::session_queue::KickSource::ArtifactDeleted,
    );
    session_outcome
}

/// Delete a pending commit (one with no SHA) by its DB id.
/// This does NOT touch git — it only removes the DB record and optionally its session.
///
/// Runs [`delete_pending_commit_impl`] on the blocking pool, for the reason
/// given on [`delete_review`]; only the handle lookups run inline.
#[tauri::command(rename_all = "camelCase")]
pub async fn delete_pending_commit(
    registry: tauri::State<'_, Arc<session_runner::SessionRegistry>>,
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    app_handle: tauri::AppHandle,
    commit_id: String,
    delete_session: Option<bool>,
) -> Result<(), String> {
    let store = crate::get_store(&store)?;
    let registry = Arc::clone(&registry);
    tauri::async_runtime::spawn_blocking(move || {
        delete_pending_commit_impl(
            &store,
            &registry,
            &app_handle,
            &commit_id,
            delete_session.unwrap_or(false),
        )
    })
    .await
    .map_err(|e| format!("delete_pending_commit task failed: {e}"))?
}

/// The body of [`delete_pending_commit`], shared with the web dispatcher's
/// arm.
///
/// A queued commit is the FIFO barrier in front of everything queued after
/// it, so the kick here is what lets those rows start once the barrier is
/// gone — without it they waited for a client's follow-up drain.
pub(crate) fn delete_pending_commit_impl<R: tauri::Runtime>(
    store: &Arc<Store>,
    registry: &session_runner::SessionRegistry,
    app_handle: &tauri::AppHandle<R>,
    commit_id: &str,
    delete_session: bool,
) -> Result<(), String> {
    let commit = store
        .get_commit(commit_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Commit not found: {commit_id}"))?;

    // Safety check: only allow deleting commits that have no SHA (pending/failed)
    if commit.sha.is_some() {
        return Err(
            "Cannot use delete_pending_commit for commits with a SHA. Use delete_commit instead."
                .to_string(),
        );
    }

    // Clean up reviews created at or after this commit
    cleanup_reviews_after_commit(store, registry, &commit);

    // Read before the commit goes: the store removes a session that is not
    // running with its last artifact.
    let session = commit
        .session_id
        .as_deref()
        .and_then(|sid| store.get_session(sid).ok().flatten());

    // As in `delete_note_impl`: a kept session is cancelled if queued, a
    // failed delete is reported, and the branch is kicked either way.
    let session_outcome = match commit.session_id.as_deref() {
        // A session that is landing this commit holds the branch's worktree
        // through its row. Its run is stopped and puts the worktree back
        // before anything is deleted, so the kick below starts the
        // branch's next session in a worktree that is settled.
        Some(sid) if delete_session => {
            crate::branches::independent_cleanup::delete_once_integration_has_settled(
                store,
                registry,
                sid,
                || {
                    store.delete_commit(commit_id).map_err(|e| e.to_string())?;
                    Ok(store.delete_session(sid).map_err(|e| {
                        format!("Failed to delete session {sid} of commit {commit_id}: {e}")
                    }))
                },
            )?
        }
        Some(sid) => {
            // The store removes a session that is not running with its last
            // artifact, so this delete can take the row as well.
            if let Some(session) = session.as_ref() {
                crate::branches::independent_cleanup::renew_kept_refs_before_delete(store, session);
            }
            store.delete_commit(commit_id).map_err(|e| e.to_string())?;
            crate::session_commands::cancel_queued_session_of_deleted_artifact(
                store, app_handle, sid,
            )
        }
        None => {
            store.delete_commit(commit_id).map_err(|e| e.to_string())?;
            Ok(())
        }
    };
    crate::session_queue::kick(
        app_handle,
        &commit.branch_id,
        crate::session_queue::KickSource::ArtifactDeleted,
    );
    // The side worktree of an independent commit session held the commit
    // this was to become. With the pending commit gone it has nothing to
    // land, whether or not its row was kept.
    if let Some(session) = session {
        crate::branches::independent_cleanup::release_deleted_session(store, registry, session);
    }

    session_outcome
}

/// Delete a commit: resets the branch HEAD to the parent commit,
/// removing the git commit, then cleans up the DB record and session.
///
/// Only works for the tip commit (HEAD) of the branch's worktree.
/// Returns an error if the commit is not the current HEAD.
#[tauri::command(rename_all = "camelCase")]
pub async fn delete_commit(
    registry: tauri::State<'_, Arc<session_runner::SessionRegistry>>,
    store: tauri::State<'_, Mutex<Option<Arc<Store>>>>,
    branch_id: String,
    commit_sha: String,
    delete_session: Option<bool>,
) -> Result<(), String> {
    let store = crate::get_store(&store)?;
    let registry = Arc::clone(&registry);
    delete_commit_impl(registry, store, branch_id, commit_sha, delete_session).await
}

pub(crate) async fn delete_commit_impl(
    registry: Arc<session_runner::SessionRegistry>,
    store: Arc<Store>,
    branch_id: String,
    commit_sha: String,
    delete_session: Option<bool>,
) -> Result<(), String> {
    crate::project_transfer::ensure_branch_not_transferring(&branch_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let branch = store
            .get_branch(&branch_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Branch not found: {branch_id}"))?;

        // For a local branch, held from the check for a landing in progress
        // until the rows are gone, so that none starts under the reset or
        // has its row deleted from under it. A remote branch has no
        // independent sessions.
        let launch_lock = branch
            .workspace_name
            .is_none()
            .then(|| crate::session_commands::branch_session_launch_lock_for(&branch_id));
        let _launching = launch_lock
            .as_ref()
            .map(|lock| lock.lock().unwrap_or_else(|p| p.into_inner()));

        if let Some(ref ws_name) = branch.workspace_name {
            // Remote branch: use blox::ws_exec with a single atomic shell command
            let repo_subpath = branches::resolve_branch_workspace_subpath(&store, &branch)
                .map_err(|e| e.to_string())?;
            let resolved_path = match repo_subpath.as_deref() {
                Some(subpath) => branches::resolve_workspace_repo_path(ws_name, subpath)
                    .map_err(|e| e.to_string())?,
                None => ".".to_string(),
            };

            // Single round-trip script: verify HEAD, get parent, reset.
            // Passing commit_sha as an argument avoids TOCTOU races.
            let script = concat!(
                "cd \"$1\" && ",
                "head=$(git rev-parse HEAD) && ",
                "case \"$head\" in \"$2\"*) ;; *) case \"$2\" in \"$head\"*) ;; *) ",
                "echo \"NOT_HEAD:$head\" >&2; exit 1 ;; esac ;; esac && ",
                "if ! git rev-parse \"$2^\" >/dev/null 2>&1; then ",
                "echo \"INITIAL_COMMIT\" >&2; exit 1; fi && ",
                "parent=$(git rev-parse \"$2^\") && ",
                "git reset --hard \"$parent\""
            );

            // Tracked: the `reset --hard` rewrites the worktree by the
            // commit's diff (see `run_workspace_git`).
            blox::ws_exec(
                ws_name,
                ExecMode::Tracked,
                &["sh", "-c", script, "_", &resolved_path, &commit_sha],
            )
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("NOT_HEAD:") {
                    // Extract the actual HEAD sha from the error
                    if let Some(head) = msg.split("NOT_HEAD:").nth(1) {
                        let head = head
                            .trim()
                            .trim_end_matches(|c: char| !c.is_ascii_hexdigit());
                        let short_commit = &commit_sha[..7.min(commit_sha.len())];
                        let short_head = &head[..7.min(head.len())];
                        format!(
                            "Can only delete the latest commit. {} is not HEAD ({})",
                            short_commit, short_head
                        )
                    } else {
                        format!("Remote delete failed: {e}")
                    }
                } else if msg.contains("INITIAL_COMMIT") {
                    "Cannot delete the initial commit".to_string()
                } else {
                    format!("Remote delete failed: {e}")
                }
            })?;
        } else {
            // Local branch: use local worktree
            let workdir = store
                .get_workdir_for_branch(&branch_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("No worktree for branch: {branch_id}"))?;

            let worktree = Path::new(&workdir.path);

            commit_delete::ensure_no_integration_is_landing(&store, &branch_id)?;

            // Verify the commit is the current HEAD
            let head_sha = git::get_head_sha(worktree).map_err(|e| e.to_string())?;
            if !head_sha.starts_with(&commit_sha)
                && !commit_sha.starts_with(&head_sha)
                && head_sha != commit_sha
            {
                return Err(format!(
                    "Can only delete the latest commit. {} is not HEAD ({})",
                    &commit_sha[..7.min(commit_sha.len())],
                    &head_sha[..7.min(head_sha.len())]
                ));
            }

            // Find the parent commit
            let parent = git::get_parent_commit(worktree, &commit_sha)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "Cannot delete the initial commit".to_string())?;

            // Reset to parent — this removes the commit from the branch
            git::reset_to_commit(worktree, &parent).map_err(|e| e.to_string())?;
        }

        // Clean up DB record if one exists
        if let Ok(Some(db_commit)) = store.get_commit_by_sha(&branch_id, &commit_sha) {
            // Clean up reviews created at or after this commit
            cleanup_reviews_after_commit(&store, &registry, &db_commit);

            commit_delete::delete_commit_rows(
                &store,
                &registry,
                &db_commit,
                delete_session.unwrap_or(false),
            );
        }

        Ok(())
    })
    .await
    .map_err(|e| format!("Delete task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Span;
    use crate::store::models::{
        Branch, Comment, Commit, MessageRole, Note, PipelineExecution, PipelineKind, Project,
        ReviewScope, Session, SessionStatus, Workdir,
    };
    use crate::test_utils::TempGitRepo;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use uuid::Uuid;

    struct TempPath {
        path: PathBuf,
    }

    impl TempPath {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!("staged-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn run_git(repo: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        command
            .arg("-c")
            .arg("core.hooksPath=/dev/null")
            .arg("-C")
            .arg(repo)
            .args(args);
        crate::git::strip_git_env(&mut command);

        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn clone_repo(origin: &TempGitRepo) -> TempPath {
        let clone_dir = TempPath::new("clone");
        let mut command = Command::new("git");
        command.arg("clone").arg(origin.path()).arg(&clone_dir.path);
        crate::git::strip_git_env(&mut command);
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "git clone failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        run_git(
            &clone_dir.path,
            &["config", "user.email", "test@example.com"],
        );
        run_git(&clone_dir.path, &["config", "user.name", "Test"]);
        clone_dir
    }

    fn remote_backed_feature() -> (TempGitRepo, TempPath) {
        let origin = TempGitRepo::new();
        origin.write_file("file.txt", "base\n");
        origin.commit("base");

        let clone = clone_repo(&origin);
        run_git(&clone.path, &["checkout", "-b", "feature"]);
        fs::write(clone.path.join("file.txt"), "base\nfeature\n").unwrap();
        run_git(&clone.path, &["add", "."]);
        run_git(&clone.path, &["commit", "-m", "feature"]);
        run_git(&clone.path, &["push", "origin", "feature:feature"]);
        run_git(&clone.path, &["fetch", "origin", "main", "feature"]);
        (origin, clone)
    }

    fn repo_with_visible_and_stale_commit() -> (TempGitRepo, String, String) {
        let repo = TempGitRepo::new();
        repo.write_file("file.txt", "base\n");
        repo.commit("base");
        repo.run_git(&["update-ref", "refs/remotes/origin/main", "main"]);
        repo.run_git(&["checkout", "-b", "feature"]);
        repo.write_file("file.txt", "base\nvisible\n");
        let visible_sha = repo.commit("visible change");
        repo.write_file("file.txt", "base\nvisible\nstale\n");
        let stale_sha = repo.commit("stale change");
        repo.run_git(&["reset", "--hard", &visible_sha]);

        (repo, visible_sha, stale_sha)
    }

    fn store_with_branch_path(path: &Path) -> (Arc<Store>, Branch) {
        let store = Arc::new(Store::in_memory().unwrap());
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();
        let workdir = Workdir::new(&project.id, path.to_str().unwrap()).with_branch(&branch.id);
        store.create_workdir(&workdir).unwrap();

        (store, branch)
    }

    fn store_with_branch(repo: &TempGitRepo) -> (Arc<Store>, Branch) {
        store_with_branch_path(repo.path())
    }

    #[test]
    fn reset_branch_to_remote_resets_diverged_branch_and_cleans_worktree() {
        let (origin, clone) = remote_backed_feature();
        fs::write(clone.path.join("local.txt"), "local\n").unwrap();
        run_git(&clone.path, &["add", "."]);
        run_git(&clone.path, &["commit", "-m", "local"]);

        origin.run_git(&["checkout", "feature"]);
        origin.write_file("origin.txt", "origin\n");
        let origin_sha = origin.commit("origin");

        fs::write(clone.path.join("file.txt"), "dirty\n").unwrap();
        fs::write(clone.path.join("untracked.txt"), "untracked\n").unwrap();
        let (store, branch) = store_with_branch_path(&clone.path);

        reset_branch_to_remote_impl(&store, &branch.id).unwrap();

        let head = run_git(&clone.path, &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        let upstream = run_git(&clone.path, &["rev-parse", "origin/feature"])
            .trim()
            .to_string();
        assert_eq!(head, upstream);
        assert_eq!(head, origin_sha);
        assert!(!clone.path.join("local.txt").exists());
        assert!(!clone.path.join("untracked.txt").exists());
        assert!(clone.path.join("origin.txt").exists());
        assert_eq!(run_git(&clone.path, &["status", "--porcelain"]).trim(), "");
    }

    #[test]
    fn reset_branch_to_remote_rejects_local_ahead_branch() {
        let (_origin, clone) = remote_backed_feature();
        fs::write(clone.path.join("local.txt"), "local\n").unwrap();
        run_git(&clone.path, &["add", "."]);
        run_git(&clone.path, &["commit", "-m", "local"]);
        let local_sha = run_git(&clone.path, &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        let (store, branch) = store_with_branch_path(&clone.path);

        let err = reset_branch_to_remote_impl(&store, &branch.id).unwrap_err();

        assert!(err.contains("only available when the branch has diverged"));
        assert_eq!(
            run_git(&clone.path, &["rev-parse", "HEAD"])
                .trim()
                .to_string(),
            local_sha
        );
    }

    #[test]
    fn reset_branch_to_remote_rejects_missing_upstream() {
        let origin = TempGitRepo::new();
        origin.write_file("file.txt", "base\n");
        origin.commit("base");
        let clone = clone_repo(&origin);
        run_git(&clone.path, &["checkout", "-b", "feature"]);
        fs::write(clone.path.join("file.txt"), "base\nfeature\n").unwrap();
        run_git(&clone.path, &["add", "."]);
        run_git(&clone.path, &["commit", "-m", "feature"]);
        let (store, branch) = store_with_branch_path(&clone.path);

        let err = reset_branch_to_remote_impl(&store, &branch.id).unwrap_err();

        assert!(err.contains("origin/feature does not exist"));
    }

    #[test]
    fn reset_branch_to_remote_rejects_wrong_checked_out_branch() {
        let (_origin, clone) = remote_backed_feature();
        run_git(&clone.path, &["checkout", "-b", "other"]);
        let (store, branch) = store_with_branch_path(&clone.path);

        let err = reset_branch_to_remote_impl(&store, &branch.id).unwrap_err();

        assert!(err.contains("checked out on other"));
    }

    #[test]
    fn reset_branch_to_remote_rejects_detached_head() {
        let (_origin, clone) = remote_backed_feature();
        let head = run_git(&clone.path, &["rev-parse", "HEAD"]);
        run_git(&clone.path, &["checkout", "--detach", head.trim()]);
        let (store, branch) = store_with_branch_path(&clone.path);

        let err = reset_branch_to_remote_impl(&store, &branch.id).unwrap_err();

        assert!(err.contains("HEAD is detached"));
    }

    /// The marker the impl sets for the forced-start gate is RAII: a reset
    /// refused by validation — deep in, after the git state was computed —
    /// must clear it, or "Start now" would stay withheld on the branch until
    /// the app restarts.
    #[test]
    fn failed_reset_clears_the_worktree_operation_marker() {
        let (_origin, clone) = remote_backed_feature();
        fs::write(clone.path.join("local.txt"), "local\n").unwrap();
        run_git(&clone.path, &["add", "."]);
        run_git(&clone.path, &["commit", "-m", "local"]);
        let (store, branch) = store_with_branch_path(&clone.path);

        let err = reset_branch_to_remote_impl(&store, &branch.id).unwrap_err();

        assert!(err.contains("only available when the branch has diverged"));
        assert!(!crate::session_commands::branch_worktree_operation_in_flight(&branch.id));
    }

    /// Same for discard, on the earliest error return the impl has.
    #[test]
    fn failed_discard_clears_the_worktree_operation_marker() {
        let store = Arc::new(Store::in_memory().unwrap());
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();

        let err = discard_worktree_changes_impl(&store, &branch.id, None).unwrap_err();

        assert!(err.contains("No worktree for branch"));
        assert!(!crate::session_commands::branch_worktree_operation_in_flight(&branch.id));
    }

    #[test]
    fn build_branch_timeline_hides_reviews_for_commits_missing_from_git_history() {
        let (repo, visible_sha, stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let visible_review = Review::new(&branch.id, &visible_sha, ReviewScope::Commit);
        let stale_review = Review::new(&branch.id, &stale_sha, ReviewScope::Commit);
        store.create_review(&visible_review).unwrap();
        store.create_review(&stale_review).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        assert_eq!(timeline.commits.len(), 1);
        assert_eq!(timeline.commits[0].sha, visible_sha);
        assert_eq!(timeline.reviews.len(), 1);
        assert_eq!(timeline.reviews[0].id, visible_review.id);
    }

    #[test]
    fn build_branch_timeline_hides_stale_reviews_with_only_agent_comments() {
        let (repo, _visible_sha, stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let stale_review = Review::new(&branch.id, &stale_sha, ReviewScope::Commit);
        let agent_comment = Comment::new("file.txt", Span::new(2, 3), "Agent note")
            .with_author(CommentAuthor::Agent);
        store.create_review(&stale_review).unwrap();
        store.add_comment(&stale_review.id, &agent_comment).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        assert_eq!(timeline.commits.len(), 1);
        assert!(timeline.reviews.is_empty());
    }

    #[test]
    fn build_branch_timeline_keeps_stale_reviews_with_user_comments() {
        let (repo, _visible_sha, stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let stale_review = Review::new(&branch.id, &stale_sha, ReviewScope::Commit);
        let user_comment = Comment::new("file.txt", Span::new(2, 3), "Please follow up");
        store.create_review(&stale_review).unwrap();
        store.add_comment(&stale_review.id, &user_comment).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        assert_eq!(timeline.commits.len(), 1);
        assert_eq!(timeline.reviews.len(), 1);
        assert_eq!(timeline.reviews[0].id, stale_review.id);
        assert_eq!(timeline.reviews[0].comment_count, 1);
        assert_eq!(timeline.reviews[0].annotation_count, 0);
        assert_eq!(timeline.reviews[0].warning_count, 0);
    }

    #[test]
    fn build_branch_timeline_counts_review_comments_by_type() {
        let (repo, visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let review = Review::new(&branch.id, &visible_sha, ReviewScope::Commit);
        store.create_review(&review).unwrap();
        let agent_comment = |content: &str, comment_type: CommentType| {
            Comment::new("file.txt", Span::new(2, 3), content)
                .with_author(CommentAuthor::Agent)
                .with_comment_type(comment_type)
        };
        for comment in [
            agent_comment("Bug", CommentType::Issue),
            agent_comment("Another bug", CommentType::Issue),
            agent_comment("Careful", CommentType::Warning),
            agent_comment("FYI", CommentType::Information),
            agent_comment("Also FYI", CommentType::Information),
            // Untyped user comments count as plain comments.
            Comment::new("file.txt", Span::new(4, 4), "Please follow up"),
        ] {
            store.add_comment(&review.id, &comment).unwrap();
        }
        // Soft-deleted comments are excluded from every count.
        let deleted = agent_comment("Gone", CommentType::Warning);
        store.add_comment(&review.id, &deleted).unwrap();
        store.delete_comment(&deleted.id).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        assert_eq!(timeline.reviews.len(), 1);
        let item = &timeline.reviews[0];
        assert_eq!(item.comment_count, 4);
        assert_eq!(item.annotation_count, 2);
        assert_eq!(item.warning_count, 1);
    }

    #[test]
    fn build_branch_timeline_hides_stale_reviews_with_deleted_user_comments() {
        let (repo, _visible_sha, stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let stale_review = Review::new(&branch.id, &stale_sha, ReviewScope::Commit);
        let user_comment = Comment::new("file.txt", Span::new(2, 3), "Please follow up");
        store.create_review(&stale_review).unwrap();
        store.add_comment(&stale_review.id, &user_comment).unwrap();
        store.delete_comment(&user_comment.id).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        assert_eq!(timeline.commits.len(), 1);
        assert!(timeline.reviews.is_empty());
    }

    fn running_session(store: &Arc<Store>, prompt: &str, acp_title: Option<&str>) -> Session {
        let session = Session::new_running(prompt, Path::new("/tmp"));
        store.create_session(&session).unwrap();
        if let Some(title) = acp_title {
            store
                .update_session_acp_title(&session.id, Some(title))
                .unwrap();
        }
        session
    }

    #[test]
    fn build_branch_timeline_pending_commit_prefers_acp_title_over_prompt() {
        let (repo, _visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let titled = running_session(&store, "fix the login bug", Some("Fix login token refresh"));
        let untitled = running_session(&store, "add more tests", None);
        let titled_commit = Commit::new_pending(&branch.id).with_session(&titled.id);
        let untitled_commit = Commit::new_pending(&branch.id).with_session(&untitled.id);
        store.create_commit(&titled_commit).unwrap();
        store.create_commit(&untitled_commit).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let subject_of = |commit_id: &str| {
            timeline
                .commits
                .iter()
                .find(|c| c.id.as_deref() == Some(commit_id))
                .unwrap()
                .subject
                .clone()
        };
        assert_eq!(subject_of(&titled_commit.id), "Fix login token refresh");
        assert_eq!(subject_of(&untitled_commit.id), "add more tests");
    }

    /// The pending row of a queued rebase pipeline carries the pipeline kind,
    /// so the frontend can withhold the Rebase button without matching on the
    /// subject (which an agent-pushed ACP title can replace mid-pipeline).
    #[test]
    fn build_branch_timeline_pending_commit_carries_pipeline_kind() {
        let (repo, _visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let mut rebase = Session::new_queued("Rebase branch");
        rebase.pipeline = Some(PipelineExecution::from_steps(&[]).with_kind(PipelineKind::Rebase));
        store.create_session(&rebase).unwrap();
        let plain = running_session(&store, "add more tests", None);
        let rebase_commit = Commit::new_pending(&branch.id).with_session(&rebase.id);
        let plain_commit = Commit::new_pending(&branch.id).with_session(&plain.id);
        store.create_commit(&rebase_commit).unwrap();
        store.create_commit(&plain_commit).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let kind_of = |commit_id: &str| {
            timeline
                .commits
                .iter()
                .find(|c| c.id.as_deref() == Some(commit_id))
                .unwrap()
                .pipeline_kind
                .clone()
        };
        assert_eq!(kind_of(&rebase_commit.id), Some(PipelineKind::Rebase));
        assert_eq!(kind_of(&plain_commit.id), None);
    }

    /// A queued restack that waits for the push of the branch it is stacked
    /// on ("Restack children") names that branch on its pending row, so the
    /// client can say what the row is queued behind. A queued row with no
    /// such dependency, and one whose dependency is on its own branch, name
    /// none. Neither does the restack once the push has ended: it is then
    /// about to start or to be skipped.
    #[test]
    fn build_branch_timeline_pending_commit_names_the_branch_it_waits_on() {
        let (repo, _visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);
        let parent = Branch::new(&branch.project_id, "feat-parent", "main");
        store.create_branch(&parent).unwrap();

        let mut parent_push = Session::new_queued("Push").with_branch(&parent.id);
        parent_push.pipeline =
            Some(PipelineExecution::from_steps(&[]).with_kind(PipelineKind::Push));
        store.create_session(&parent_push).unwrap();
        let queued_rebase = |depends_on: Option<&str>| {
            let mut rebase = Session::new_queued("Rebase branch").with_branch(&branch.id);
            rebase.pipeline = Some(
                PipelineExecution::from_steps(&[])
                    .with_kind(PipelineKind::Rebase)
                    .with_depends_on_session_id(depends_on.map(str::to_string)),
            );
            store.create_session(&rebase).unwrap();
            let commit = Commit::new_pending(&branch.id).with_session(&rebase.id);
            store.create_commit(&commit).unwrap();
            (rebase, commit)
        };
        let (restack, restack_commit) = queued_rebase(Some(&parent_push.id));
        let (_, plain_commit) = queued_rebase(None);
        let (_, same_branch_commit) = queued_rebase(Some(&restack.id));

        let waits_on = |commit_id: &str| {
            build_branch_timeline(&store, &branch.id)
                .unwrap()
                .commits
                .into_iter()
                .find(|c| c.id.as_deref() == Some(commit_id))
                .unwrap()
                .waits_on_branch
        };
        assert_eq!(waits_on(&restack_commit.id).as_deref(), Some("feat-parent"));
        assert_eq!(waits_on(&plain_commit.id), None);
        assert_eq!(waits_on(&same_branch_commit.id), None);

        // On the wire it is `waitsOnBranch`, and absent when there is none.
        let timeline = build_branch_timeline(&store, &branch.id).unwrap();
        let wire = serde_json::to_value(&timeline.commits).unwrap();
        let rows = wire.as_array().unwrap();
        let row = |commit_id: &str| {
            rows.iter()
                .find(|row| row["id"] == commit_id)
                .unwrap()
                .clone()
        };
        assert_eq!(row(&restack_commit.id)["waitsOnBranch"], "feat-parent");
        assert!(row(&plain_commit.id).get("waitsOnBranch").is_none());

        store
            .update_session_status(&parent_push.id, SessionStatus::Completed, None, None)
            .unwrap();
        assert_eq!(waits_on(&restack_commit.id), None);
    }

    /// The row of an independent commit session carries the session's phase:
    /// the same `queued` or `running` status reads differently in each one,
    /// and the client's queue rules leave an implementing session out of the
    /// branch worktree's count. The timeline carries the cap on those
    /// sessions too, so the client mirrors it without a number of its own.
    #[test]
    fn build_branch_timeline_commit_carries_independent_phase_and_cap() {
        use crate::store::IndependentPhase;

        let (repo, _visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let implementing = Session::new_running("add a cache", Path::new("/tmp")).as_independent();
        let mut waiting = Session::new_queued("add an index").as_independent();
        waiting.independent_phase = Some(IndependentPhase::AwaitingIntegration);
        let serial = running_session(&store, "add more tests", None);
        store.create_session(&implementing).unwrap();
        store.create_session(&waiting).unwrap();
        let implementing_commit = Commit::new_pending(&branch.id).with_session(&implementing.id);
        let waiting_commit = Commit::new_pending(&branch.id).with_session(&waiting.id);
        let serial_commit = Commit::new_pending(&branch.id).with_session(&serial.id);
        for commit in [&implementing_commit, &waiting_commit, &serial_commit] {
            store.create_commit(commit).unwrap();
        }

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let row = |commit_id: &str| {
            timeline
                .commits
                .iter()
                .find(|c| c.id.as_deref() == Some(commit_id))
                .unwrap()
        };
        assert_eq!(
            row(&implementing_commit.id).independent_phase,
            Some(IndependentPhase::Implementing)
        );
        assert_eq!(
            row(&waiting_commit.id).independent_phase,
            Some(IndependentPhase::AwaitingIntegration)
        );
        assert_eq!(row(&serial_commit.id).independent_phase, None);
        // Git-backed rows on the branch have no session here, so no phase.
        assert!(timeline
            .commits
            .iter()
            .filter(|c| c.session_id.is_none())
            .all(|c| c.independent_phase.is_none()));

        // On the wire: the phase in the store's spelling, and absent for a
        // serial session, so existing rows serialise as they did.
        let json = serde_json::to_value(&timeline).unwrap();
        let wire_row = |commit_id: &str| {
            json["commits"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["id"] == commit_id)
                .unwrap()
                .clone()
        };
        assert_eq!(
            wire_row(&implementing_commit.id)["independentPhase"],
            "implementing"
        );
        assert_eq!(
            wire_row(&waiting_commit.id)["independentPhase"],
            "awaiting_integration"
        );
        assert!(wire_row(&serial_commit.id)
            .get("independentPhase")
            .is_none());
        assert_eq!(
            json["independentImplementCap"],
            crate::session_commands::INDEPENDENT_IMPLEMENT_CAP
        );
    }

    /// A pending commit row says which agent its session is set to run on,
    /// and whether a queued one has a conversation to resume. The client
    /// reads both to offer "Start in parallel" only where the backend would
    /// take it: the mode depends on the agent, and a session launch resume
    /// put back on the queue has already worked in the branch's worktree.
    #[test]
    fn build_branch_timeline_pending_commit_carries_provider_and_resume() {
        let (repo, _visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let fresh = Session::new_queued("add a cache").with_branch(&branch.id);
        let on_codex = Session::new_queued("add an index")
            .with_branch(&branch.id)
            .with_provider("codex");
        // An immediate start's placeholder is not a conversation.
        let placeholder = Session::new_queued("add a queue")
            .with_branch(&branch.id)
            .with_agent(&format!(
                "{}1",
                crate::session_commands::PENDING_BRANCH_START_AGENT_ID_PREFIX
            ));
        // Ran, cut short by a quit, and re-queued with its conversation.
        let requeued = Session::new_running("add more tests", Path::new("/tmp"))
            .with_branch(&branch.id)
            .with_agent("acp-live");
        // The same conversation, at work: only a queued row waits to resume.
        let running = Session::new_running("add a log", Path::new("/tmp"))
            .with_branch(&branch.id)
            .with_agent("acp-busy");
        let sessions = [&fresh, &on_codex, &placeholder, &requeued, &running];
        let commits: Vec<Commit> = sessions
            .iter()
            .map(|session| {
                store.create_session(session).unwrap();
                let commit = Commit::new_pending(&branch.id).with_session(&session.id);
                store.create_commit(&commit).unwrap();
                commit
            })
            .collect();
        assert!(store
            .transition_from_running(
                &requeued.id,
                crate::store::SessionStatus::Cancelled,
                None,
                Some(&crate::store::CompletionReason::AppQuit),
            )
            .unwrap());
        assert!(store.transition_app_quit_to_queued(&requeued.id).unwrap());

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let row = |index: usize| {
            timeline
                .commits
                .iter()
                .find(|c| c.id.as_deref() == Some(commits[index].id.as_str()))
                .unwrap()
        };
        let resumes: Vec<bool> = (0..sessions.len())
            .map(|index| row(index).resumes_conversation)
            .collect();
        assert_eq!(resumes, [false, false, false, true, false]);
        assert_eq!(row(0).session_provider, None);
        assert_eq!(row(1).session_provider.as_deref(), Some("codex"));
        // Git-backed rows carry neither.
        assert!(timeline
            .commits
            .iter()
            .filter(|c| c.session_id.is_none())
            .all(|c| c.session_provider.is_none() && !c.resumes_conversation));

        // On the wire: absent unless set, so existing rows serialise as
        // they did.
        let json = serde_json::to_value(&timeline).unwrap();
        let wire_row = |index: usize| {
            json["commits"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["id"] == commits[index].id.as_str())
                .unwrap()
                .clone()
        };
        assert!(wire_row(0).get("sessionProvider").is_none());
        assert!(wire_row(0).get("resumesConversation").is_none());
        assert_eq!(wire_row(1)["sessionProvider"], "codex");
        assert_eq!(wire_row(3)["resumesConversation"], true);
    }

    #[test]
    fn build_branch_timeline_running_note_preserves_stored_title() {
        let (repo, _visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let titled = running_session(&store, "write up the plan", Some("Plan: staged rollout"));
        let untitled = running_session(&store, "summarize findings", None);
        let titled_note = Note::new(&branch.id, "write up the plan", "").with_session(&titled.id);
        let untitled_note =
            Note::new(&branch.id, "summarize findings", "").with_session(&untitled.id);
        store.create_note(&titled_note).unwrap();
        store.create_note(&untitled_note).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let title_of = |note_id: &str| {
            timeline
                .notes
                .iter()
                .find(|n| n.id == note_id)
                .unwrap()
                .title
                .clone()
        };
        assert_eq!(title_of(&titled_note.id), "write up the plan");
        assert_eq!(title_of(&untitled_note.id), "summarize findings");
    }

    #[test]
    fn build_branch_timeline_note_carries_chat_activity() {
        let (repo, _visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let session = running_session(&store, "write up the plan", None);
        // Written well before its reply: a read only counts replies past the note.
        let session_note = Note {
            updated_at: 0,
            ..Note::new(&branch.id, "Plan", "body").with_session(&session.id)
        };
        store.create_note(&session_note).unwrap();
        let written_note =
            Note::new(&branch.id, "Draft", "body").with_subtype(Note::SUBTYPE_WRITTEN);
        store.create_note(&written_note).unwrap();
        store
            .add_session_message(&session.id, MessageRole::Assistant, "a reply")
            .unwrap();
        store.mark_session_chat_read(&session.id).unwrap();
        let (last_reply_at, read_at) = store.session_chat_activity(&session.id).unwrap();
        assert!(last_reply_at.is_some() && read_at.is_some());

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let chat_of = |note_id: &str| {
            let item = timeline.notes.iter().find(|n| n.id == note_id).unwrap();
            (item.last_chat_message_at, item.chat_read_at)
        };
        assert_eq!(chat_of(&session_note.id), (last_reply_at, read_at));
        // A note with no session has no chat to show.
        assert_eq!(chat_of(&written_note.id), (None, None));
    }

    #[test]
    fn build_branch_timeline_resumed_note_ignores_prompt_as_session_title() {
        let (repo, _visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);
        let session = running_session(
            &store,
            "Revise the findings",
            Some("<instructions>Write # <Title> followed by the note.</instructions>\n\n# Branch history\nPrevious findings"),
        );
        let body = "Findings.\n\n| Change | Result |\n| --- | --- |\n| Fix | Pass |";
        let mut note = Note::new(&branch.id, "Saved findings", body).with_session(&session.id);
        note.completed_at = Some(note.created_at);
        store.create_note(&note).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        assert_eq!(timeline.notes.len(), 1);
        let displayed = &timeline.notes[0];
        assert_eq!(displayed.session_status.as_deref(), Some("running"));
        assert_eq!(displayed.title, note.title);
        assert_eq!(displayed.content, body);
        assert_eq!(displayed.completed_at, note.completed_at);
    }

    #[test]
    fn build_branch_timeline_running_review_shows_acp_title() {
        let (repo, visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let session = running_session(&store, "review the change", Some("Review: token refresh"));
        let untitled_review =
            Review::new(&branch.id, &visible_sha, ReviewScope::Commit).with_session(&session.id);
        store.create_review(&untitled_review).unwrap();

        let stored_session = running_session(&store, "another review", Some("Should not display"));
        let mut stored_review = Review::new(&branch.id, &visible_sha, ReviewScope::Commit)
            .with_session(&stored_session.id);
        stored_review.title = Some("Stored review title".to_string());
        store.create_review(&stored_review).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let title_of = |review_id: &str| {
            timeline
                .reviews
                .iter()
                .find(|r| r.id == review_id)
                .unwrap()
                .title
                .clone()
        };
        assert_eq!(
            title_of(&untitled_review.id),
            Some("Review: token refresh".to_string())
        );
        assert_eq!(
            title_of(&stored_review.id),
            Some("Stored review title".to_string())
        );
    }

    #[test]
    fn build_branch_timeline_completed_artifacts_ignore_acp_title() {
        let (repo, visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let session = running_session(&store, "the prompt", Some("Interim ACP title"));
        store
            .update_session_status(&session.id, SessionStatus::Completed, None, None)
            .unwrap();

        let commit = Commit::new_with_sha(&branch.id, &visible_sha).with_session(&session.id);
        store.create_commit(&commit).unwrap();
        let note = Note::new(&branch.id, "Final note title", "note body").with_session(&session.id);
        store.create_note(&note).unwrap();
        let review =
            Review::new(&branch.id, &visible_sha, ReviewScope::Commit).with_session(&session.id);
        store.create_review(&review).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let landed = timeline
            .commits
            .iter()
            .find(|c| c.sha == visible_sha)
            .unwrap();
        assert_eq!(landed.subject, "visible change");
        assert_eq!(timeline.notes[0].title, "Final note title");
        assert_eq!(timeline.reviews[0].title, None);
    }

    /// A failed row's copy depends on why its session ended — a deleted
    /// workstation is not a crash — so each artifact carries the session's
    /// message alongside its completion reason.
    #[test]
    fn build_branch_timeline_failed_artifacts_carry_the_sessions_error() {
        let (repo, visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let session = running_session(&store, "the prompt", None);
        store
            .update_session_status(
                &session.id,
                SessionStatus::Error,
                Some("The workstation no longer exists"),
                Some(&crate::store::CompletionReason::Crashed),
            )
            .unwrap();
        let pending = Commit::new_pending(&branch.id).with_session(&session.id);
        store.create_commit(&pending).unwrap();
        let note = Note::new(&branch.id, "Plan", "").with_session(&session.id);
        store.create_note(&note).unwrap();
        let review =
            Review::new(&branch.id, &visible_sha, ReviewScope::Commit).with_session(&session.id);
        store.create_review(&review).unwrap();
        let unsessioned = Note::new(&branch.id, "Written", "by hand");
        store.create_note(&unsessioned).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let gone = Some("The workstation no longer exists");
        let failed_commit = timeline
            .commits
            .iter()
            .find(|c| c.id.as_deref() == Some(pending.id.as_str()))
            .unwrap();
        assert_eq!(failed_commit.completion_reason.as_deref(), Some("crashed"));
        assert_eq!(failed_commit.session_error_message.as_deref(), gone);
        let note_of = |id: &str| timeline.notes.iter().find(|n| n.id == id).unwrap();
        assert_eq!(note_of(&note.id).session_error_message.as_deref(), gone);
        assert_eq!(note_of(&unsessioned.id).session_error_message, None);
        assert_eq!(timeline.reviews[0].session_error_message.as_deref(), gone);
    }

    /// A paused row's Resume button reads "Resume now" only when the session
    /// will resume by itself, so each artifact carries its session's answer.
    /// The two sessions pause on the same network failure; one was in the
    /// middle of a tool call and is left for a manual resume.
    #[test]
    fn build_branch_timeline_paused_artifacts_say_whether_they_will_resume() {
        use crate::rate_limit_scheduler::{pause_for_rate_limit, NETWORK_PAUSE_KIND};
        use crate::store::MessageRole;

        let (repo, visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);
        let paused_session = |mid_tool_call: bool| {
            let session = Session::new_running("the prompt", Path::new("/tmp")).with_agent("agent");
            store.create_session(&session).unwrap();
            if mid_tool_call {
                store
                    .add_session_message(&session.id, MessageRole::ToolCall, "{}")
                    .unwrap();
            }
            assert!(pause_for_rate_limit(
                &store,
                None,
                &session.id,
                Some("Internal error: API Error: Unable to connect to API (ECONNREFUSED)"),
                None,
                Some(NETWORK_PAUSE_KIND),
                10_000,
            )
            .unwrap());
            session
        };
        let waiting = paused_session(false);
        let manual = paused_session(true);

        let waiting_commit = Commit::new_pending(&branch.id).with_session(&waiting.id);
        let manual_commit = Commit::new_pending(&branch.id).with_session(&manual.id);
        store.create_commit(&waiting_commit).unwrap();
        store.create_commit(&manual_commit).unwrap();
        let waiting_note = Note::new(&branch.id, "Plan", "").with_session(&waiting.id);
        let manual_note = Note::new(&branch.id, "Audit", "").with_session(&manual.id);
        let written_note = Note::new(&branch.id, "Written", "by hand");
        for note in [&waiting_note, &manual_note, &written_note] {
            store.create_note(note).unwrap();
        }
        let waiting_review =
            Review::new(&branch.id, &visible_sha, ReviewScope::Commit).with_session(&waiting.id);
        let manual_review =
            Review::new(&branch.id, &visible_sha, ReviewScope::Commit).with_session(&manual.id);
        store.create_review(&waiting_review).unwrap();
        store.create_review(&manual_review).unwrap();

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();

        let commit = |id: &str| {
            let commit = timeline
                .commits
                .iter()
                .find(|c| c.id.as_deref() == Some(id));
            commit.unwrap()
        };
        let note = |id: &str| timeline.notes.iter().find(|n| n.id == id).unwrap();
        let review = |id: &str| timeline.reviews.iter().find(|r| r.id == id).unwrap();
        for paused in [
            commit(&waiting_commit.id).completion_reason.as_deref(),
            commit(&manual_commit.id).completion_reason.as_deref(),
            note(&waiting_note.id).completion_reason.as_deref(),
            note(&manual_note.id).completion_reason.as_deref(),
            review(&waiting_review.id).completion_reason.as_deref(),
            review(&manual_review.id).completion_reason.as_deref(),
        ] {
            assert_eq!(paused, Some("rate_limited"));
        }
        assert!(commit(&waiting_commit.id).will_auto_resume);
        assert!(!commit(&manual_commit.id).will_auto_resume);
        assert!(note(&waiting_note.id).will_auto_resume);
        assert!(!note(&manual_note.id).will_auto_resume);
        assert!(!note(&written_note.id).will_auto_resume);
        assert!(review(&waiting_review.id).will_auto_resume);
        assert!(!review(&manual_review.id).will_auto_resume);
        // Commits with no session of ours never promise a resume.
        assert!(timeline
            .commits
            .iter()
            .filter(|c| c.session_id.is_none())
            .all(|c| !c.will_auto_resume));

        // The app reads the field in camel case, on each kind of row.
        let sent = serde_json::to_value(&timeline).unwrap();
        for kind in ["commits", "notes", "reviews"] {
            let rows = sent[kind].as_array().unwrap();
            assert!(
                rows.iter().any(|row| row["willAutoResume"] == true)
                    && rows.iter().any(|row| row["willAutoResume"] == false),
                "{kind}: {rows:?}"
            );
        }

        // The single-note lookup the note dialog uses builds the same row.
        let stored_note = store.get_note(&waiting_note.id).unwrap().unwrap();
        assert!(crate::note_commands::note_to_timeline_item(&store, stored_note).will_auto_resume);
    }

    // ── local arm: one config read, one state build, one log ───────────

    /// The local arm reads the user identity with the branch's upstream in
    /// one config call and marks the user's commits from it.
    #[test]
    fn build_branch_timeline_marks_own_commits_from_the_config_read() {
        let (repo, visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();
        assert_eq!(timeline.commits.len(), 1);
        assert_eq!(timeline.commits[0].sha, visible_sha);
        assert!(timeline.commits[0].is_own_commit);
        let state = timeline.git_state.unwrap();
        assert_eq!(state.base.commits_since_fork, 0);
        assert_eq!(state.upstream.r#ref, "origin/feature");
        assert!(!state.upstream.exists);
        assert!(state.expected_branch_matches);

        repo.run_git(&[
            "-c",
            "user.name=Other",
            "-c",
            "user.email=other@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "theirs",
        ]);
        let timeline = build_branch_timeline(&store, &branch.id).unwrap();
        assert_eq!(timeline.commits.len(), 2);
        assert_eq!(timeline.commits[0].subject, "theirs");
        assert!(!timeline.commits[0].is_own_commit);
        assert!(timeline.commits[1].is_own_commit);
    }

    /// An upstream on another remote, or on the base, is not compared
    /// against; an upstream on origin under another name is.
    #[test]
    fn build_branch_timeline_takes_the_upstream_from_the_same_config_read() {
        let (repo, visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        let (store, branch) = store_with_branch(&repo);

        repo.run_git(&["config", "branch.feature.remote", "fork"]);
        repo.run_git(&["config", "branch.feature.merge", "refs/heads/feature"]);
        let state = build_branch_timeline(&store, &branch.id)
            .unwrap()
            .git_state
            .unwrap();
        assert_eq!(state.upstream.r#ref, "origin/feature");
        assert!(!state.upstream.exists);

        repo.run_git(&["config", "branch.feature.remote", "origin"]);
        repo.run_git(&["config", "branch.feature.merge", "refs/heads/main"]);
        let state = build_branch_timeline(&store, &branch.id)
            .unwrap()
            .git_state
            .unwrap();
        assert_eq!(state.upstream.r#ref, "origin/feature");

        repo.run_git(&["config", "branch.feature.merge", "refs/heads/feature-x"]);
        repo.run_git(&["update-ref", "refs/remotes/origin/feature-x", &visible_sha]);
        let state = build_branch_timeline(&store, &branch.id)
            .unwrap()
            .git_state
            .unwrap();
        assert_eq!(state.upstream.r#ref, "origin/feature-x");
        assert!(state.upstream.exists);
        assert_eq!(state.upstream.relation, git::UpstreamRelation::InSync);
    }

    /// Nothing on the branch yet: an empty commit list, not an error.
    #[test]
    fn build_branch_timeline_with_no_commits_ahead_is_empty() {
        let repo = TempGitRepo::new();
        repo.write_file("file.txt", "base\n");
        let base_sha = repo.commit("base");
        repo.run_git(&["update-ref", "refs/remotes/origin/main", &base_sha]);
        repo.run_git(&["checkout", "-b", "feature"]);
        let (store, branch) = store_with_branch(&repo);

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();
        assert!(timeline.commits.is_empty());
        let state = timeline.git_state.unwrap();
        assert_eq!(state.head_sha.as_deref(), Some(base_sha.as_str()));
        assert_eq!(state.base.sha.as_deref(), Some(base_sha.as_str()));
    }

    /// Without `origin/main` the commit log has no range to run over, which
    /// fails the build the way it always has.
    #[test]
    fn build_branch_timeline_without_the_base_ref_fails() {
        let repo = TempGitRepo::new();
        repo.write_file("file.txt", "base\n");
        repo.commit("base");
        repo.run_git(&["checkout", "-b", "feature"]);
        let (store, branch) = store_with_branch(&repo);

        let err = build_branch_timeline(&store, &branch.id).unwrap_err();
        assert!(
            err.contains("Failed to get commits since base"),
            "unexpected error: {err}"
        );
    }

    /// A detached checkout still lists its commits and reports the state.
    #[test]
    fn build_branch_timeline_on_a_detached_head_lists_commits() {
        let (repo, visible_sha, _stale_sha) = repo_with_visible_and_stale_commit();
        repo.run_git(&["checkout", "--detach", &visible_sha]);
        let (store, branch) = store_with_branch(&repo);

        let timeline = build_branch_timeline(&store, &branch.id).unwrap();
        assert_eq!(timeline.commits.len(), 1);
        let state = timeline.git_state.unwrap();
        assert!(state.detached_head);
        assert!(!state.expected_branch_matches);
    }

    /// The identity cache is refreshed by every build and only answers when
    /// a build could not read the identity itself.
    #[test]
    fn remembered_identity_is_refreshed_and_only_fills_a_failed_read() {
        let key = format!("test:{}", Uuid::new_v4());
        let unread = remember_git_user_identity(&key, None);
        assert!(unread.name.is_none() && unread.email.is_none());

        let read = remember_git_user_identity(
            &key,
            Some(GitUserIdentity {
                name: Some("Matt".into()),
                email: None,
            }),
        );
        assert_eq!(read.name.as_deref(), Some("Matt"));

        let fallback = remember_git_user_identity(&key, None);
        assert_eq!(fallback.name.as_deref(), Some("Matt"));

        let cleared = remember_git_user_identity(
            &key,
            Some(GitUserIdentity {
                name: None,
                email: None,
            }),
        );
        assert!(cleared.name.is_none());
        assert!(remember_git_user_identity(&key, None).name.is_none());
    }

    /// A config read that fails outright — git complaining on stderr, not its
    /// silent "no match" — keeps the identity the last build read and
    /// compares against the branch's own name. Only a successful read may
    /// replace the remembered identity, and a successful empty read does.
    #[test]
    fn failed_config_read_keeps_the_remembered_identity_and_the_local_name() {
        let key = format!("test:{}", Uuid::new_v4());
        let (remote_branch, identity) = local_identity_and_remote_branch(
            &key,
            "feature-x-2",
            "main",
            Ok(git::BranchConfigSnapshot {
                upstream_remote: Some("origin".into()),
                upstream_merge: Some("refs/heads/feature-x".into()),
                user_name: Some("Matt".into()),
                user_email: Some("matt@example.com".into()),
            }),
        );
        assert_eq!(remote_branch, "feature-x");
        assert_eq!(identity.name.as_deref(), Some("Matt"));
        assert_eq!(identity.email.as_deref(), Some("matt@example.com"));

        let (remote_branch, identity) = local_identity_and_remote_branch(
            &key,
            "feature-x-2",
            "main",
            Err(git::GitError::CommandFailed(
                "fatal: bad config line 1 in file .git/config\n".into(),
            )),
        );
        assert_eq!(remote_branch, "feature-x-2");
        assert_eq!(identity.name.as_deref(), Some("Matt"));
        assert_eq!(identity.email.as_deref(), Some("matt@example.com"));
        // The cache was left as it was, not overwritten with an empty identity.
        assert_eq!(
            remember_git_user_identity(&key, None).email.as_deref(),
            Some("matt@example.com")
        );

        let (remote_branch, identity) = local_identity_and_remote_branch(
            &key,
            "feature-x-2",
            "main",
            Ok(git::BranchConfigSnapshot::default()),
        );
        assert_eq!(remote_branch, "feature-x-2");
        assert!(identity.name.is_none() && identity.email.is_none());
        assert!(remember_git_user_identity(&key, None).email.is_none());
    }

    // ── timeline ordering across a rebase ───────────────────────────────

    fn parsed_commit(line: &str) -> CommitTimelineItem {
        let store = Arc::new(Store::in_memory().unwrap());
        let commits = parse_commit_lines(&store, "branch-1", &[line.to_string()]);
        commits.into_iter().next().unwrap()
    }

    #[test]
    fn parse_commit_lines_takes_its_timestamp_from_author_time() {
        let commit = parsed_commit(
            "abc123\x1fabc123a\x1fTest\x1ftest@example.com\x1f9100\x1f1100\x1ffeat: parser",
        );

        assert_eq!(commit.subject, "feat: parser");
        assert_eq!(commit.timestamp, 1100);
        assert_eq!(commit.sort_timestamp, 1100);
    }

    fn commit_at(subject: &str, timestamp: i64, order: i64) -> CommitTimelineItem {
        CommitTimelineItem {
            id: None,
            sha: format!("sha-{order}"),
            short_sha: format!("sha-{order}"),
            subject: subject.to_string(),
            author: "Test".to_string(),
            author_email: "test@example.com".to_string(),
            timestamp,
            sort_timestamp: timestamp,
            order,
            session_id: None,
            session_status: None,
            completion_reason: None,
            session_error_message: None,
            pipeline_kind: None,
            independent_phase: None,
            session_provider: None,
            resumes_conversation: false,
            waits_on_branch: None,
            rate_limit_resets_at: None,
            rate_limit_kind: None,
            will_auto_resume: false,
            is_own_commit: false,
        }
    }

    /// A cherry-picked commit keeps its original author date, which would sort
    /// it above the commit it actually follows. The clamp pins it down instead.
    #[test]
    fn clamp_keeps_out_of_order_author_dates_in_branch_order() {
        // Newest-first, as `git log` emits.
        let mut commits = vec![
            commit_at("fix: lexer", 300, 2),
            commit_at("chore: cherry-picked", 100, 1),
            commit_at("feat: parser", 200, 0),
        ];

        clamp_commit_sort_timestamps(&mut commits);

        assert_eq!(
            commits.iter().map(|c| c.sort_timestamp).collect::<Vec<_>>(),
            vec![300, 200, 200]
        );
        assert_eq!(
            commits.iter().map(|c| c.timestamp).collect::<Vec<_>>(),
            vec![300, 100, 200],
            "the rendered author dates stay untouched"
        );
    }

    #[test]
    fn clamp_leaves_already_increasing_author_dates_alone() {
        let mut commits = vec![commit_at("fix: lexer", 300, 1), commit_at("feat", 200, 0)];

        clamp_commit_sort_timestamps(&mut commits);

        assert_eq!(
            commits.iter().map(|c| c.sort_timestamp).collect::<Vec<_>>(),
            vec![300, 200]
        );
    }

    /// Commit the working tree with a fixed author date, leaving the committer
    /// date at "now" — the same split a rebase creates.
    fn commit_authored_at(repo: &TempGitRepo, message: &str, author_epoch: i64) -> String {
        repo.run_git(&["add", "."]);
        repo.run_git(&[
            "commit",
            "--date",
            &format!("@{author_epoch} +0000"),
            "-m",
            message,
        ]);
        repo.run_git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn committer_time(repo: &TempGitRepo, sha: &str) -> i64 {
        repo.run_git(&["show", "-s", "--format=%ct", sha])
            .trim()
            .parse()
            .unwrap()
    }

    /// The timeline interleaves commits with notes by timestamp. A rebase
    /// rewrites every committer date to "now" while notes keep their DB times,
    /// so sorting on committer time would sink every commit below every note.
    /// Author dates survive the rewrite, so the interleaving does too.
    #[test]
    fn build_branch_timeline_keeps_notes_interleaved_across_a_rebase() {
        const FIRST_AUTHORED_AT: i64 = 1_700_000_000;
        const NOTE_WRITTEN_AT: i64 = 1_700_000_100;
        const SECOND_AUTHORED_AT: i64 = 1_700_000_200;

        let repo = TempGitRepo::new();
        repo.write_file("base.txt", "base\n");
        let base_sha = repo.commit("chore: base");
        repo.run_git(&["update-ref", "refs/remotes/origin/main", &base_sha]);

        repo.run_git(&["checkout", "-b", "feature"]);
        repo.write_file("parser.txt", "parser\n");
        commit_authored_at(&repo, "feat: parser", FIRST_AUTHORED_AT);
        repo.write_file("lexer.txt", "lexer\n");
        let old_head = commit_authored_at(&repo, "fix: lexer", SECOND_AUTHORED_AT);

        let (store, branch) = store_with_branch(&repo);
        let mut note = Note::new(&branch.id, "Plan", "the plan");
        note.created_at = NOTE_WRITTEN_AT * 1000;
        note.updated_at = note.created_at;
        note.completed_at = Some(note.created_at);
        store.create_note(&note).unwrap();

        let before = build_branch_timeline(&store, &branch.id).unwrap();
        assert_eq!(
            timeline_order(&before),
            vec!["feat: parser", "Plan", "fix: lexer"],
            "the note was written between the two commits"
        );

        // Move the base out from under the branch, then really rebase onto it.
        repo.run_git(&["checkout", "main"]);
        repo.write_file("moved.txt", "moved\n");
        let moved_base = repo.commit("chore: move base");
        repo.run_git(&["update-ref", "refs/remotes/origin/main", &moved_base]);
        repo.run_git(&["checkout", "feature"]);
        repo.run_git(&["rebase", "--signoff", "origin/main"]);
        let new_head = repo.run_git(&["rev-parse", "HEAD"]).trim().to_string();
        assert_ne!(new_head, old_head, "the rebase must rewrite the SHAs");

        let after = build_branch_timeline(&store, &branch.id).unwrap();

        assert_eq!(
            timeline_order(&after),
            vec!["feat: parser", "Plan", "fix: lexer"],
            "the note must stay between the two commits after the rebase"
        );
        assert_eq!(
            after
                .commits
                .iter()
                .map(|c| c.timestamp)
                .collect::<Vec<_>>(),
            vec![SECOND_AUTHORED_AT, FIRST_AUTHORED_AT],
            "the rewritten commits keep their original author dates"
        );
        // The committer dates really are elsewhere — a `%ct` sort would put
        // both commits after the note rather than around it.
        assert!(
            committer_time(&repo, &new_head) > NOTE_WRITTEN_AT,
            "committer time is 'now', long after the note was written"
        );
    }

    /// Commit subjects and note titles, merged and sorted the way the frontend
    /// does it (`BranchTimeline.svelte`): ascending sort timestamp, `order`
    /// breaking ties between commits.
    fn timeline_order(timeline: &BranchTimeline) -> Vec<&str> {
        let mut items: Vec<(i64, i64, &str)> = timeline
            .commits
            .iter()
            .map(|c| (c.sort_timestamp, c.order, c.subject.as_str()))
            .chain(timeline.notes.iter().map(|n| {
                (
                    n.completed_at.unwrap_or(n.created_at) / 1000,
                    0,
                    n.title.as_str(),
                )
            }))
            .collect();
        items.sort_by_key(|(timestamp, order, _)| (*timestamp, *order));
        items.into_iter().map(|(_, _, label)| label).collect()
    }
}
