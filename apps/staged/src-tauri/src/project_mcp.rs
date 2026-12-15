//! MCP server for project sessions.
//! Exposes the repo-session tools (`start_repo_session`, `wait_for_repo_session`,
//! `wake_when_repo_sessions_end`, `cancel_repo_session`, `continue_repo_session`) and
//! `add_project_repo` to the agent.

use std::sync::Arc;

use base64::Engine;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerConfig};
use rmcp::service::RequestContext;
use rmcp::{schemars, tool, tool_handler, tool_router, RoleServer, ServerHandler};
use tauri::AppHandle;

use crate::actions::{ActionExecutor, ActionRegistry};
use crate::mcp_http_server::{run_blocking, serve_mcp, McpHttpServer};
use crate::mcp_progress::send_progress_keepalives;
use crate::session_commands::{CommitMode, ContinueOutcome};
use crate::session_runner::{SessionRegistry, TurnCancellation};
use crate::store::{
    AcpConfigSelection, Branch, MessageRole, ProjectRepo, Session, SessionMessage, SessionStatus,
    Store,
};

pub(crate) mod cancel;
mod commit_mode;
mod wait;
mod wake;
pub(crate) mod wakeup_target;

use commit_mode::RepoSessionCommitMode;

/// What outcome the caller expects from a `start_repo_session` call.
#[derive(Debug, Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum RepoSessionOutcome {
    /// The session should produce a "detached" note in the repository — a note that
    /// stands alone in the repo's visible timeline, not aggregated under a project note.
    /// A note stub is created and the agent is instructed to deliver the note by calling
    /// the `write_note` tool (its assistant text is not saved).
    NoteInRepo,
    /// The session should make code changes and create a commit. A pending commit record
    /// is created and the agent is instructed to commit with a signed-off conventional
    /// commit message.
    Commit,
    /// The session should run an AI code review of the changes on the repo's branch.
    /// A review record is created and populated with a confidence title and inline
    /// comments when the session completes.
    CodeReview,
    /// The session should produce a note attached to this project session's parent
    /// project note. Behaves like `NoteInRepo` (a note stub bound to the spawned repo
    /// session) but the note is additionally linked to the parent via
    /// `parent_project_note_id`, so it is hidden from the repo's visible timeline and
    /// aggregated under the parent (referenced as `#note:<id>`).
    ChildNote,
}

/// Build the note stub for a `note_in_repo` / `child_note` repo-session outcome.
///
/// The stub is empty until the spawned session's `write_note` call (or, as a
/// logged fallback, its `---`-separated final text) fills it in the
/// post-completion hooks. The note is bound to the spawned repo session. When `parent_project_note_id`
/// is `Some` (a `child_note` outcome with a parent project note in scope), the
/// note is additionally attached to that parent so it is aggregated under it and
/// excluded from the repo's visible timeline. When `None`, the note falls back to
/// a plain detached note — identical to a `note_in_repo` outcome — rather than
/// erroring; this is the safe behavior when a `child_note` is requested without a
/// parent in scope (e.g. a non-project session).
fn build_repo_note_stub(
    branch_id: &str,
    instructions: &str,
    session_id: &str,
    parent_project_note_id: Option<&str>,
) -> crate::store::Note {
    let mut note = crate::store::Note::new(branch_id, instructions, "").with_session(session_id);
    if let Some(parent_id) = parent_project_note_id {
        note = note.with_parent_project_note(parent_id);
    }
    note
}

/// Build the queued session row for a `start_repo_session` call.
///
/// The parent link is stamped here rather than per-outcome so all four
/// outcomes are attributable to the project session that requested them —
/// `parent_project_note_id` only ever covers `child_note`.
///
/// An independent commit session's row starts in the implementing phase,
/// which is what has the queue start it beside the branch's other work.
fn build_repo_session_stub(
    instructions: &str,
    branch_id: &str,
    parent_session_id: &str,
    provider: Option<&str>,
    acp_config_selection: Option<AcpConfigSelection>,
    commit_mode: CommitMode,
) -> Session {
    let mut session = Session::new_queued(instructions)
        .with_branch(branch_id)
        .with_parent_session(parent_session_id);
    if commit_mode == CommitMode::Independent {
        session = session.as_independent();
    }
    if let Some(provider) = provider {
        session = session.with_provider(provider);
    }
    if let Some(selection) = acp_config_selection {
        session = session.with_acp_config_selection(selection);
    }
    session
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct StartRepoSessionParams {
    /// GitHub repo slug present in the project, e.g. "org/repo".
    pub repo: String,
    /// Subpath within the repository (for monorepos), e.g. "packages/api".
    /// Must match exactly the subpath used when the repo was added to the project.
    /// Use `null` / omit if the repo was added without a subpath (whole-repo).
    pub subpath: Option<String>,
    /// Instructions to give the agent, stating this session's one goal. Notes previously
    /// created for this repo are available to the session, so you can refer to them by name
    /// (e.g. "refer to the architecture overview note") or by hashtag reference such as
    /// `#note:<id>`, `#commit:<sha>`, or `#review:<id>`; that is how work following on from
    /// an earlier session gets its context, rather than by reusing that session.
    ///
    /// For `"code_review"` leave this empty for a standard review of the branch's
    /// changes. Provide instructions only when there is something specific you want
    /// looked into or have concerns about (e.g. "focus on the migration ordering").
    pub instructions: String,
    /// What the session should produce. Controls the prompt given to the agent and what
    /// artifact (if any) is created in the database.
    ///
    /// - `"child_note"`: Prefer this for research/planning spawned by this project
    ///   session, so the work attaches to this project note and stays out of the repo's
    ///   visible timeline. The returned `artifact.id` is the child note's id; reference
    ///   it from the project note as `#note:<id>`. Useful for architecture overviews,
    ///   plans, research, and reviews delegated from a project session.
    /// - `"note_in_repo"`: A "detached" note that stands alone in the repo's visible
    ///   timeline. Use this only when the note should stand alone in the repo rather than
    ///   be aggregated under this project note.
    /// - `"commit"`: Use this to request code changes. Agent makes code changes and
    ///   creates a signed-off commit with a conventional commit message.
    /// - `"code_review"`: Use this to request an AI code review of the changes on the
    ///   repo's branch. Produces a review with a confidence title and inline comments
    ///   anchored to the diff.
    pub expected_outcome: RepoSessionOutcome,
    /// How a `"commit"` session runs beside the repository's other sessions.
    /// Omit it for the default, `"serial"`: commit sessions in one repository
    /// run one at a time, in the order started, each seeing the work before it.
    ///
    /// `"independent"` implements the change in a private worktree, in parallel
    /// with the repository's other sessions, then lands its commits on the
    /// branch in the order the sessions were started. Use it only for a change
    /// that does not depend on other unfinished work in that repository and is
    /// unlikely to touch the same files. A session that builds on another
    /// session's output should wait for that session or stay serial.
    ///
    /// Only valid with `expected_outcome: "commit"`. Where it is not available
    /// (a remote workspace, or an agent that cannot land from a second
    /// worktree) the session runs serially and the result says so.
    pub commit_mode: Option<RepoSessionCommitMode>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct WaitForRepoSessionParams {
    /// Opaque handle returned by `start_repo_session`.
    pub repo_session_id: String,
    /// How long to wait for completion before returning the current state.
    /// Without an MCP progress token, each wait is capped at 30 seconds; poll again
    /// with the same handle if the session is still queued or running.
    #[serde(default = "default_wait_for_completion_seconds")]
    pub wait_for_completion_seconds: u64,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CancelRepoSessionParams {
    /// Opaque handle returned by `start_repo_session`.
    pub repo_session_id: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ContinueRepoSessionParams {
    /// Opaque handle returned by `start_repo_session`.
    pub repo_session_id: String,
    /// The follow-up for the repo session's agent, toward the goal the session
    /// already has: a correction, the answer to a question it raised, or a
    /// retry or fix of a failed, cancelled, or unsatisfactory result for that
    /// same outcome. Not new work — that needs a new `start_repo_session`.
    /// Written as an instruction to that agent, not as a report to the user.
    pub message: String,
}

fn default_wait_for_completion_seconds() -> u64 {
    240
}

const REPO_SESSION_ACTIVITY_PREVIEW_MAX_CHARS: usize = 240;

#[derive(Debug, Default, serde::Serialize)]
struct RepoSessionActivity {
    last_activity_at: Option<i64>,
    /// When the session's agent last received a user message — the original
    /// instructions or a `continue_repo_session` follow-up, whichever is
    /// latest — so a parent that continued the session can confirm the
    /// message landed in its transcript by comparing this with the time of
    /// its own call (the tool description says so).
    last_user_message_at: Option<i64>,
    last_message: Option<RepoSessionActivityEntry>,
    last_tool_call: Option<RepoSessionActivityEntry>,
    last_tool_result: Option<RepoSessionActivityEntry>,
    counts: RepoSessionActivityCounts,
}

#[derive(Debug, serde::Serialize)]
struct RepoSessionActivityEntry {
    role: String,
    created_at: i64,
    preview: String,
}

#[derive(Debug, Default, serde::Serialize)]
struct RepoSessionActivityCounts {
    assistant_messages: usize,
    tool_calls: usize,
    tool_results: usize,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum RepoArtifactKind {
    Note,
    Commit,
    Review,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct RepoSessionHandle {
    session_id: String,
    artifact_kind: RepoArtifactKind,
    artifact_id: String,
}

struct ResolvedRepoTarget {
    repo: ProjectRepo,
    branch: Branch,
}

/// The `start_line` / `end_line` pair reported for a review comment.
///
/// Comment spans are stored the way the review prompt asks for them: 0-indexed
/// lines from the "after" side of the diff with an exclusive end. The payload
/// reports 1-indexed inclusive lines instead — what the field names imply to
/// the reading agent, and the same conversion review comments already get when
/// they're posted to GitHub. An empty span (`start == end`, an anchor covering
/// no lines) collapses to the single line it sits on rather than reporting an
/// end before the start.
fn comment_line_range(span: crate::git::Span) -> (u32, u32) {
    let start_line = span.start.saturating_add(1);
    (start_line, span.end.max(start_line))
}

/// The ACP config selection a queued repo session should carry.
///
/// The parent project session's selection names config and value IDs that only
/// exist on the parent's own provider, so it is inherited only when the repo
/// session runs on that provider. When review provider resolution falls back
/// to a different agent, the selection is dropped: the fallback agent would
/// fail config application at session start, and because a retried
/// `start_repo_session` stamps the handler's selection onto a fresh row, the
/// failure would repeat on every retry rather than self-heal.
fn inherited_acp_config_selection(
    inherited_provider: Option<&str>,
    session_provider: Option<&str>,
    selection: Option<&AcpConfigSelection>,
) -> Option<AcpConfigSelection> {
    if session_provider == inherited_provider {
        selection.cloned()
    } else {
        None
    }
}

impl ProjectToolsHandler {
    /// Run `f` against a clone of this handler on the blocking pool, so the
    /// store calls in it never hold a shared-runtime worker while they wait
    /// on the store lock.
    async fn blocking<T, F>(&self, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&ProjectToolsHandler) -> T + Send + 'static,
    {
        let handler = self.clone();
        run_blocking(move || f(&handler)).await
    }

    /// Create `start_repo_session`'s queued session row and the stub of the
    /// artifact it is expected to produce. Synchronous store writes; run it
    /// through [`Self::blocking`].
    fn create_repo_session_rows(
        &self,
        instructions: &str,
        expected_outcome: RepoSessionOutcome,
        branch_id: &str,
        session_provider: Option<&str>,
        acp_config_selection: Option<AcpConfigSelection>,
        commit_mode: CommitMode,
    ) -> Result<(crate::store::Session, String, RepoArtifactKind), String> {
        let session = build_repo_session_stub(
            instructions,
            branch_id,
            &self.parent_session_id,
            session_provider,
            acp_config_selection,
            commit_mode,
        );
        self.store
            .create_session(&session)
            .map_err(|e| format!("Error creating queued session: {e}"))?;

        let (artifact_id, artifact_kind) = match expected_outcome {
            RepoSessionOutcome::NoteInRepo => {
                let note = build_repo_note_stub(branch_id, instructions, &session.id, None);
                let note_id = note.id.clone();
                self.store
                    .create_note(&note)
                    .map_err(|e| format!("Error creating note stub: {e}"))?;
                (note_id, RepoArtifactKind::Note)
            }
            RepoSessionOutcome::ChildNote => {
                // Attach the note to the parent project note so it is aggregated
                // under it and hidden from the repo timeline. With no parent in
                // scope (e.g. a non-project session), fall back to a plain
                // detached note rather than erroring.
                let note = build_repo_note_stub(
                    branch_id,
                    instructions,
                    &session.id,
                    self.parent_project_note_id.as_deref(),
                );
                let note_id = note.id.clone();
                self.store
                    .create_note(&note)
                    .map_err(|e| format!("Error creating child note stub: {e}"))?;
                (note_id, RepoArtifactKind::Note)
            }
            RepoSessionOutcome::Commit => {
                let commit = crate::store::Commit::new_pending(branch_id).with_session(&session.id);
                let commit_id = commit.id.clone();
                self.store
                    .create_commit(&commit)
                    .map_err(|e| format!("Error creating commit stub: {e}"))?;
                (commit_id, RepoArtifactKind::Commit)
            }
            RepoSessionOutcome::CodeReview => {
                // The commit_sha is filled in at drain time, when the workspace
                // exists and the branch tip can be read (same as queued user
                // review sessions).
                let review =
                    crate::store::Review::new(branch_id, "", crate::store::ReviewScope::Branch)
                        .with_session(&session.id);
                let review_id = review.id.clone();
                self.store
                    .create_review(&review)
                    .map_err(|e| format!("Error creating review stub: {e}"))?;
                (review_id, RepoArtifactKind::Review)
            }
        };

        Ok((session, artifact_id, artifact_kind))
    }

    /// `cancel_repo_session`'s body: synchronous store and registry work, run
    /// through [`Self::blocking`]. The cancel itself is
    /// [`cancel::cancel_repo_session`], which a user's Stop of this project
    /// session runs for each of its repo sessions too.
    fn cancel_repo_session_now(&self, repo_session_id: &str, handle: &RepoSessionHandle) -> String {
        if let Err(e) = cancel::cancel_repo_session(
            &self.store,
            &self.registry,
            &self.app_handle,
            &handle.session_id,
        ) {
            return e;
        }

        match Self::repo_session_payload(&self.store, repo_session_id, handle) {
            Ok(payload) => payload.to_string(),
            Err(e) => e,
        }
    }

    /// Cancel `session_id`, a repo session this call has just started or
    /// restarted, if the user has stopped this project session's turn
    /// meanwhile. Synchronous; run it through [`Self::blocking`].
    ///
    /// The Stop cancelled the repo sessions it found, and this call's was
    /// not yet there to be found: see [`cancel::parent_stop_requested`].
    ///
    /// `Ok(false)`: the turn was not stopped, and nothing was done.
    /// `Ok(true)`: it was, and the repo session is cancelled. `Err`: it
    /// was, and the cancel failed twice, so the repo session is as this
    /// call left it and the caller must not say otherwise.
    ///
    /// The cancel is tried a second time because a failure here is a store
    /// write that failed, and nothing else will come back for this session:
    /// the Stop has read its list. Trying again cannot race a start. A row
    /// `start_repo_session` has just written has not been kicked, and for a
    /// session `continue_repo_session` restarted the cancel is the same
    /// whatever the session is doing by now.
    fn cancel_if_parent_stopped(&self, session_id: &str) -> Result<bool, String> {
        if !cancel::parent_stop_requested(&self.turn) {
            return Ok(false);
        }
        log::info!(
            "[project_mcp] project session {} was stopped; cancelling repo session {session_id},              which it started as the Stop arrived",
            self.parent_session_id
        );
        let cancel = || {
            cancel::cancel_repo_session(&self.store, &self.registry, &self.app_handle, session_id)
        };
        cancel()
            .or_else(|e| {
                log::warn!(
                    "[project_mcp] failed to cancel repo session {session_id} of stopped                      project session {}; trying once more: {e}",
                    self.parent_session_id
                );
                cancel()
            })
            .map(|()| true)
    }

    fn resolve_repo_target(
        &self,
        repo_slug: &str,
        subpath: Option<&str>,
    ) -> Result<ResolvedRepoTarget, String> {
        let repos = self
            .store
            .list_project_repos(&self.project_id)
            .map_err(|e| format!("Error listing repos: {e}"))?;
        let repo = repos
            .iter()
            .find(|r| r.github_repo == repo_slug && r.subpath.as_deref() == subpath)
            .cloned()
            .ok_or_else(|| {
                let available = repos
                    .iter()
                    .map(|r| match r.subpath.as_deref() {
                        Some(sp) => format!("{} (subpath: {sp})", r.github_repo),
                        None => r.github_repo.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "Repository '{}' with subpath {:?} not found in project. Available repos: {}",
                    repo_slug, subpath, available
                )
            })?;

        let branches = self
            .store
            .list_branches_for_project(&self.project_id)
            .map_err(|e| format!("Error listing branches: {e}"))?;
        let branch = branches
            .into_iter()
            .find(|b| b.project_repo_id.as_deref() == Some(repo.id.as_str()))
            .ok_or_else(|| {
                format!(
                    "No branch found for repo '{}'. Ensure the repo has been fully set up via add_project_repo before starting a session.",
                    repo.github_repo
                )
            })?;

        if branch.workspace_name.is_none() {
            let has_workdir = self
                .store
                .get_workdir_for_branch(&branch.id)
                .map_err(|e| format!("Error looking up worktree: {e}"))?
                .is_some();
            if !has_workdir {
                return Err(format!(
                    "No worktree found for repo '{}'. Ensure the repo has been fully set up via add_project_repo before starting a session.",
                    repo.github_repo
                ));
            }
        }

        Ok(ResolvedRepoTarget { repo, branch })
    }

    fn encode_repo_session_handle(
        session_id: &str,
        artifact_kind: RepoArtifactKind,
        artifact_id: &str,
    ) -> Result<String, String> {
        let payload = serde_json::to_vec(&RepoSessionHandle {
            session_id: session_id.to_string(),
            artifact_kind,
            artifact_id: artifact_id.to_string(),
        })
        .map_err(|e| format!("Failed to encode repo session handle: {e}"))?;
        Ok(format!(
            "repo_session_{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload)
        ))
    }

    fn decode_repo_session_handle(repo_session_id: &str) -> Result<RepoSessionHandle, String> {
        let encoded = repo_session_id
            .strip_prefix("repo_session_")
            .ok_or_else(|| format!("Invalid repo_session_id: {repo_session_id}"))?;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|e| format!("Invalid repo_session_id: {e}"))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("Invalid repo_session_id: {e}"))
    }

    fn session_state(status: SessionStatus) -> &'static str {
        match status {
            SessionStatus::Queued => "queued",
            SessionStatus::Running => "running",
            SessionStatus::Disconnected => "disconnected",
            SessionStatus::Paused => "paused",
            SessionStatus::Completed => "completed",
            SessionStatus::Cancelled => "cancelled",
            SessionStatus::Error => "failed",
        }
    }

    /// The last thing the session's agent said, which is a finished
    /// session's `output`.
    ///
    /// Staged writes rows of its own into a transcript in the agent's role:
    /// where it kept work while landing an independent commit session's
    /// commits, and that a config option fell back. They come after the
    /// agent's last message, or stand alone in a landing that needed no
    /// turn, and they are not the session's result, so they are stepped
    /// over.
    fn last_assistant_output(store: &Store, session_id: &str) -> String {
        store
            .get_session_messages(session_id)
            .ok()
            .and_then(|msgs| {
                msgs.into_iter()
                    .rfind(|m| {
                        m.role == crate::store::MessageRole::Assistant
                            && !crate::agent::is_staged_authored_row(m)
                    })
                    .map(|m| m.content)
            })
            .unwrap_or_default()
    }

    fn activity_preview(content: &str) -> String {
        let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut chars = normalized.chars();
        let mut preview = String::new();

        for _ in 0..REPO_SESSION_ACTIVITY_PREVIEW_MAX_CHARS {
            match chars.next() {
                Some(ch) => preview.push(ch),
                None => return preview,
            }
        }

        if chars.next().is_some() {
            preview.push_str("...");
        }

        preview
    }

    fn activity_entry(message: &SessionMessage) -> RepoSessionActivityEntry {
        RepoSessionActivityEntry {
            role: message.role.as_str().to_string(),
            created_at: message.created_at,
            preview: Self::activity_preview(&message.content),
        }
    }

    fn summarize_session_activity(
        session: &Session,
        messages: &[SessionMessage],
    ) -> RepoSessionActivity {
        let mut activity = RepoSessionActivity {
            last_activity_at: Some(session.created_at.max(session.updated_at)),
            ..Default::default()
        };

        for message in messages {
            activity.last_activity_at = Some(
                activity
                    .last_activity_at
                    .map_or(message.created_at, |at| at.max(message.created_at)),
            );

            let entry = Self::activity_entry(message);
            activity.last_message = Some(RepoSessionActivityEntry {
                role: entry.role.clone(),
                created_at: entry.created_at,
                preview: entry.preview.clone(),
            });

            match &message.role {
                MessageRole::Assistant => {
                    activity.counts.assistant_messages += 1;
                }
                MessageRole::ToolCall => {
                    activity.counts.tool_calls += 1;
                    activity.last_tool_call = Some(entry);
                }
                MessageRole::ToolResult => {
                    activity.counts.tool_results += 1;
                    activity.last_tool_result = Some(entry);
                }
                MessageRole::User => {
                    activity.last_user_message_at = Some(message.created_at);
                }
            }
        }

        activity
    }

    fn repo_session_activity(
        store: &Store,
        session: &Session,
    ) -> Result<RepoSessionActivity, String> {
        let messages = store
            .get_session_messages(&session.id)
            .map_err(|e| format!("Error loading session messages: {e}"))?;
        Ok(Self::summarize_session_activity(session, &messages))
    }

    fn repo_session_payload(
        store: &Store,
        repo_session_id: &str,
        handle: &RepoSessionHandle,
    ) -> Result<serde_json::Value, String> {
        let session = store
            .get_session(&handle.session_id)
            .map_err(|e| format!("Error loading repo session: {e}"))?
            .ok_or_else(|| format!("Repo session not found for id: {repo_session_id}"))?;
        let session_status = session.status.clone();
        let state = Self::session_state(session_status.clone());
        let mut payload = serde_json::json!({
            "repo_session_id": repo_session_id,
            "state": state,
            "artifact": {
                "type": match handle.artifact_kind {
                    RepoArtifactKind::Note => "note",
                    RepoArtifactKind::Commit => "commit",
                    RepoArtifactKind::Review => "review",
                },
                "id": handle.artifact_id,
            },
        });

        commit_mode::describe_phase(&mut payload, &session);
        payload["activity"] = serde_json::json!(Self::repo_session_activity(store, &session)?);

        if state != "queued" {
            payload["session_id"] = serde_json::Value::String(handle.session_id.clone());
        }
        if let Some(reason) = session.completion_reason.as_ref() {
            payload["completion_reason"] = serde_json::Value::String(reason.as_str().to_string());
        }
        // `paused` alone does not say whether waiting is enough. A session
        // the scheduler marked manual-only or gave up on stays paused until
        // someone resumes it, so the parent is told which kind this is; the
        // wait ends at once on the kind it cannot outwait (`wait.rs`).
        //
        // Nor does "will not resume" say whether resuming is safe. The
        // scheduler holds back a session whose turn stopped with a tool call
        // that may have been running, and a parent that resumed every such
        // child would undo that. So the reason is reported with the answer.
        if session_status == SessionStatus::Paused {
            payload["will_auto_resume"] = serde_json::Value::Bool(session.will_auto_resume);
            if let Some(reason) = crate::rate_limit_scheduler::manual_resume_reason(&session) {
                payload["manual_resume_reason"] =
                    serde_json::Value::String(reason.as_str().to_string());
            }
        }
        // A completed child has no error to report. The only message a
        // completed row carries is the hold-stopped note sweep's own marker
        // (`Store::mark_hold_stopped_note_recovery_observed`), which the
        // parent agent would read as the child having failed.
        if let Some(error) = session
            .error_message
            .as_ref()
            .filter(|_| session_status != SessionStatus::Completed)
        {
            payload["error_message"] = serde_json::Value::String(error.clone());
        }

        if matches!(
            session_status,
            SessionStatus::Completed | SessionStatus::Cancelled | SessionStatus::Error
        ) {
            match handle.artifact_kind {
                RepoArtifactKind::Note => {
                    let note = store
                        .get_note(&handle.artifact_id)
                        .map_err(|e| format!("Error loading note: {e}"))?;
                    if let Some(note) = note {
                        // The parent reads this reply with its own tools, so
                        // durable `staged-media://` references are rewritten to
                        // local temp paths the same way branch context does.
                        // Project sessions always run locally (see
                        // `start_project_session`), so there is no workspace.
                        let content =
                            crate::note_media::materialize_note_media(store, &note.content, None);
                        payload["note"] = serde_json::json!({
                            "id": note.id,
                            "title": note.title,
                            "content": content,
                            "completed_at": note.completed_at,
                        });
                    }
                }
                RepoArtifactKind::Commit => {
                    let commit = store
                        .get_commit(&handle.artifact_id)
                        .map_err(|e| format!("Error loading commit: {e}"))?;
                    if let Some(commit) = commit {
                        payload["commit"] = serde_json::json!({
                            "id": commit.id,
                            "sha": commit.sha,
                        });
                    }
                }
                RepoArtifactKind::Review => {
                    let review = store
                        .get_review(&handle.artifact_id)
                        .map_err(|e| format!("Error loading review: {e}"))?;
                    if let Some(review) = review {
                        payload["review"] = serde_json::json!({
                            "id": review.id,
                            "title": review.title,
                            "completed_at": review.completed_at,
                            "comments": review
                                .comments
                                .iter()
                                .map(|c| {
                                    let (start_line, end_line) = comment_line_range(c.span);
                                    serde_json::json!({
                                        "path": c.path,
                                        "start_line": start_line,
                                        "end_line": end_line,
                                        "type": c.comment_type.as_ref().map(|t| t.as_str()),
                                        "content": c.content,
                                    })
                                })
                                .collect::<Vec<_>>(),
                        });
                    }
                }
            }

            payload["output"] =
                serde_json::Value::String(Self::last_assistant_output(store, &handle.session_id));
        }

        Ok(payload)
    }

    /// The `continue_repo_session` reply: the session payload with how the
    /// message was delivered and, when it was not, why.
    fn continue_repo_session_payload(
        store: &Store,
        repo_session_id: &str,
        handle: &RepoSessionHandle,
        outcome: &ContinueOutcome,
    ) -> Result<serde_json::Value, String> {
        let mut payload = Self::repo_session_payload(store, repo_session_id, handle)?;
        payload["delivery"] = serde_json::Value::String(outcome.delivery().to_string());
        if let Some(reason) = outcome.reason() {
            payload["reason"] = serde_json::Value::String(reason.to_string());
        }
        Ok(payload)
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AddProjectRepoParams {
    /// GitHub repo slug to add, e.g. "org/repo".
    pub github_repo: String,
    /// Optional branch name (defaults to project's inferred name).
    pub branch_name: Option<String>,
    /// Subpath to the specific service or project within the repository.
    /// Required for monorepos — you must provide the path to the root of the
    /// relevant service or package (e.g. "packages/api" or "services/auth").
    /// If omitted for a regular repo, the whole repository is used.
    pub subpath: Option<String>,
    /// Reason this repository is being added to the project. Shown to the user
    /// in the branch card timeline so they understand why it was added. Describe what
    /// the repo is and how it relates to the project — do not include todos or details
    /// about what needs to change.
    pub reason: Option<String>,
    /// Base branch to branch off from (e.g. "main", "develop"). If omitted,
    /// the repository's default branch is detected automatically via the
    /// GitHub API.
    pub base_branch: Option<String>,
}

#[derive(Clone)]
struct ProjectToolsHandler {
    project_id: String,
    store: Arc<Store>,
    registry: Arc<SessionRegistry>,
    app_handle: AppHandle,
    action_executor: Option<Arc<ActionExecutor>>,
    action_registry: Option<Arc<ActionRegistry>>,
    /// ACP provider ID inherited from the parent project session.
    /// All repo sessions spawned by this handler use this provider.
    provider: Option<String>,
    /// ACP config selection inherited from the parent project session.
    /// Repo sessions persist it when queued so queue drain uses the selection
    /// active when the parent requested the work.
    acp_config_selection: Option<AcpConfigSelection>,
    /// Project note id of the parent project session, when this handler serves a
    /// project session. Repo sessions started with `expected_outcome="child_note"`
    /// attach their note to this parent so it is aggregated under it and hidden from
    /// the repo timeline. `None` for handlers without a parent project note in scope.
    parent_project_note_id: Option<String>,
    /// Session ID of the parent project session. Stamped onto every repo
    /// session this handler starts so the project detail view can show which
    /// repo work the parent is waiting on.
    parent_session_id: String,
    /// The cancellation of the parent project session's turn this handler
    /// serves: its token, fired when that turn is cancelled, and whether
    /// the cancel was a user's Stop. The turn's own record rather than the
    /// registry's entry for `parent_session_id`, because a tool call can
    /// outlive that entry (see [`cancel::parent_stop_requested`]).
    turn: TurnCancellation,
}

impl ProjectToolsHandler {
    #[allow(clippy::too_many_arguments)]
    fn new(
        project_id: String,
        store: Arc<Store>,
        registry: Arc<SessionRegistry>,
        app_handle: AppHandle,
        action_executor: Option<Arc<ActionExecutor>>,
        action_registry: Option<Arc<ActionRegistry>>,
        provider: Option<String>,
        acp_config_selection: Option<AcpConfigSelection>,
        parent_project_note_id: Option<String>,
        parent_session_id: String,
        turn: TurnCancellation,
    ) -> Self {
        Self {
            project_id,
            store,
            registry,
            app_handle,
            action_executor,
            action_registry,
            provider,
            acp_config_selection,
            parent_project_note_id,
            parent_session_id,
            turn,
        }
    }
}

#[tool_router]
impl ProjectToolsHandler {
    #[tool(
        description = "Enqueue an agent session in one of the project's repositories and return immediately with an opaque `repo_session_id`. Set `expected_outcome`: prefer `\"child_note\"` for research/planning spawned by this project session (the note attaches to this project note and stays out of the repo's visible timeline), use `\"note_in_repo\"` for a detached note that should stand alone in the repo, `\"commit\"` for code changes and a signed-off conventional commit, or `\"code_review\"` for an AI code review of the changes on the repo's branch. Each repo session is a single artifact — one note, one commit, or one review — with one goal and one outcome, not an ongoing worker: start a new session for every new piece of work, even in the same repo and even when it follows directly from an earlier session — a next step, a follow-up note, another commit, a review of a commit, or applying review feedback as a new commit. Earlier notes and artifacts are already in the branch history of new sessions in the same repo; point to them with hashtag references such as `#note:<id>`, `#commit:<sha>`, and `#review:<id>`, so an earlier session does not need to be reused for its context. Commit sessions in one repository run one at a time, in the order started; `commit_mode: \"independent\"` has a commit session implement in a private worktree in parallel with the others and then land its commits in start order, for a change that does not depend on other unfinished work in that repository and is unlikely to touch the same files. The `repo` + `subpath` combination must exactly match an entry already in the project."
    )]
    async fn start_repo_session(
        &self,
        Parameters(p): Parameters<StartRepoSessionParams>,
    ) -> String {
        log::debug!(
            "[project_mcp] start_repo_session called: repo={:?} subpath={:?} expected_outcome={:?} commit_mode={:?} provider={:?} instructions={:?}",
            p.repo,
            p.subpath,
            p.expected_outcome,
            p.commit_mode,
            self.provider,
            p.instructions,
        );
        let requested_commit_mode =
            match commit_mode::requested_commit_mode(&p.expected_outcome, p.commit_mode) {
                Ok(requested) => requested,
                Err(e) => return e,
            };
        let (repo, subpath) = (p.repo.clone(), p.subpath.clone());
        let target = match self
            .blocking(move |handler| handler.resolve_repo_target(&repo, subpath.as_deref()))
            .await
            .and_then(|target| target)
        {
            Ok(target) => target,
            Err(e) => return e,
        };

        // Review sessions only run on review-capable providers, so resolve (and
        // validate) the provider before creating any rows — a failure at drain
        // time would strand a queued session the drain loop can never start.
        // The provider is inherited from the parent project session rather than
        // chosen for the review, so one that can't review (e.g. an agent that
        // isn't available on remote workstations) falls back to the preferred
        // review-capable provider instead of failing a call the agent has no
        // provider parameter to work around.
        let session_provider = if matches!(p.expected_outcome, RepoSessionOutcome::CodeReview) {
            match crate::session_commands::resolve_inherited_review_provider(
                self.provider.clone(),
                target.branch.workspace_name.is_some(),
            )
            .await
            {
                Ok(provider) => Some(provider),
                Err(e) => return e,
            }
        } else {
            self.provider.clone()
        };

        // An independent commit session needs a branch and an agent that can
        // take it, and this call names neither, so where they cannot the
        // session runs serially and the result says why. Decided before any
        // row exists, like the review provider above. An independent session
        // always carries the provider that was checked: where the project
        // session has none, the one the repo session would run on anyway.
        // The selection is inherited by what the project session's provider
        // is, before a provider is filled in for an independent session:
        // filling one in names the agent a session without one runs on
        // anyway, so it changes nothing about whose selection this is.
        let acp_config_selection = inherited_acp_config_selection(
            self.provider.as_deref(),
            session_provider.as_deref(),
            self.acp_config_selection.as_ref(),
        );
        let commit_mode = match commit_mode::resolve(
            &self.store,
            &target.branch.id,
            requested_commit_mode,
            session_provider,
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(e) => return format!("Error: {e}"),
        };

        let instructions = p.instructions.clone();
        let expected_outcome = p.expected_outcome;
        let branch_id = target.branch.id.clone();
        let (row_provider, row_commit_mode) = (commit_mode.provider.clone(), commit_mode.mode);
        let ((session, artifact_id, artifact_kind), stopped) = match self
            .blocking(move |handler| {
                let rows = handler.create_repo_session_rows(
                    &instructions,
                    expected_outcome,
                    &branch_id,
                    row_provider.as_deref(),
                    acp_config_selection,
                    row_commit_mode,
                )?;
                // A Stop of this project session cancels the repo sessions
                // it has started. One that arrived while this call was
                // being served did not find this row, so it is cancelled
                // here, before the queue is asked to start it.
                let stopped = handler.cancel_if_parent_stopped(&rows.0.id);
                Ok((rows, stopped))
            })
            .await
            .and_then(|rows| rows)
        {
            Ok(rows) => rows,
            Err(e) => return e,
        };

        let repo_session_id =
            match Self::encode_repo_session_handle(&session.id, artifact_kind, &artifact_id) {
                Ok(id) => id,
                Err(e) => return e,
            };

        // Stopped while this call was being served: the queue is not asked
        // to start the session either way, and the reply says what became
        // of the row. Cancelled is the usual answer. Where the cancel
        // failed the row is still `queued`, and will start when anything
        // else moves its branch's queue, so the reply names it and says so
        // instead of reporting a cancel that did not happen.
        match stopped {
            Ok(false) => {}
            Ok(true) => return STOPPED_BEFORE_START.to_string(),
            Err(e) => {
                log::error!(
                    "[project_mcp] repo session {} of stopped project session {} could not be                      cancelled and is left queued: {e}",
                    session.id,
                    self.parent_session_id
                );
                return stopped_but_still_queued(&repo_session_id);
            }
        }

        // The session created above carries its own resolved provider on its
        // row, so the kick's drain needs no branch-wide default. The drain runs
        // on the kicker's task: a cancelled tool call can no longer abandon a
        // half-claimed row. A start that fails ends the row as `failed` with
        // its cause, where `wait_for_repo_session` reports it — before the
        // claim the drain writes it, after a few delayed retries for the
        // failures that clear on their own (`session_queue::retry`); after
        // it the start does. A branch still provisioning is not a failure: the
        // row stays `queued` until provisioning kicks the branch.
        //
        // One behaviour the inline drain this replaced had is gone with it:
        // it passed `self.provider` as the default for *other* queued rows on
        // the branch that carry no provider of their own, so when this call
        // was what moved them they started on the project session's
        // provider. The kicker drains with no default, so such rows now start
        // on the app default, as they do when any other event moves them.
        crate::session_queue::kick(
            &self.app_handle,
            &target.branch.id,
            crate::session_queue::KickSource::Mcp,
        );

        let mut result = serde_json::json!({
            "repo_session_id": repo_session_id,
            "state": "queued",
            "artifact": {
                "type": match artifact_kind {
                    RepoArtifactKind::Note => "note",
                    RepoArtifactKind::Commit => "commit",
                    RepoArtifactKind::Review => "review",
                },
                "id": artifact_id,
            },
            "repo": target.repo.github_repo,
            "subpath": target.repo.subpath,
            "branch_id": target.branch.id,
            "message": start_repo_session_next_step(&repo_session_id),
        });
        commit_mode::describe_in_start_result(&mut result, requested_commit_mode, &commit_mode);
        result.to_string()
    }

    #[tool(
        description = "Wait for a repo session started by `start_repo_session`. Returns the current state and any available artifacts for the opaque `repo_session_id`; note content references attached images and videos by local file path. `wait_for_completion_seconds` defaults to 240. Use it when you expect the session to end within a few minutes, and to read the result of a session that has ended, for which it returns at once. A longer wait belongs to `wake_when_repo_sessions_end`, which lets you end your turn and be woken when the session ends: use that instead of waiting here more than a few times. Calls without an MCP progress token return within 30 seconds; repeat the wait if the session is still queued or running, disconnected (a remote session Staged lost its connection to; it may still be working), or paused with `will_auto_resume` true (its agent hit a provider limit or lost its network connection, and Staged will resume it by itself, so it needs no follow-up). A paused session with `will_auto_resume` false and a `manual_resume_reason` will not restart by itself, so the wait returns at once and repeating the wait changes nothing; the reason says what to do. `gave_up_retrying`: Staged retried and stopped, and found no tool call that may have been running when the turn stopped, so resume it with `continue_repo_session` once the limit or the connection has likely recovered, or tell the user. `tool_call_may_have_been_running`: the turn stopped while a tool call may have been running, and Staged held the session back because nothing records whether that call finished, stopped partway or never ran. Do not resume it blindly: tell the user it needs a manual resume, or resume it with `continue_repo_session` only after you have checked the state of its work yourself, and tell it what you found; if you cannot check, tell the user. `no_agent_session`: it has no agent conversation to resume, so `continue_repo_session` cannot restart it; tell the user, or cancel it and start a new repo session. With `will_auto_resume` false and no `manual_resume_reason`, Staged has not decided yet: repeat the wait. A `failed` session reports `completion_reason` and `error_message`; `remote_agent_lost` means its remote workspace agent died under it (the message names why, such as the workstation restarting), so work it left may be uncommitted on the workspace. A completed session has finished its one goal: follow up with `continue_repo_session` only to answer a question it ended on or to fix that outcome, and start a new repo session for whatever comes next. An independent commit session reports its phase, and is queued twice: first until it can start implementing, then again after it has run, while it waits its turn to land its commits on the branch (`awaiting_integration`). It has landed when it is completed in the `integrated` phase; completed while still `implementing` means it made no commit. A landed session that is continued goes through the phases again from `implementing`, and is back in `integrated` once it has landed what it committed then, or at once if it committed nothing."
    )]
    async fn wait_for_repo_session(
        &self,
        Parameters(p): Parameters<WaitForRepoSessionParams>,
        ctx: RequestContext<RoleServer>,
    ) -> String {
        let handle = match Self::decode_repo_session_handle(&p.repo_session_id) {
            Ok(handle) => handle,
            Err(e) => return e,
        };

        let progress_token = ctx.meta.get_progress_token();
        let wait = wait::wait_for_completion(
            wait::duration(p.wait_for_completion_seconds, progress_token.is_some()),
            &ctx.ct,
            self.turn.token(),
            || {
                let repo_session_id = p.repo_session_id.clone();
                let handle = handle.clone();
                async move {
                    self.blocking(move |handler| {
                        Self::repo_session_payload(&handler.store, &repo_session_id, &handle)
                    })
                    .await
                    .and_then(|payload| payload)
                }
            },
        );
        tokio::select! {
            result = wait => result,
            _ = send_progress_keepalives(&ctx.peer, progress_token, "Waiting for repository session") => {
                unreachable!("the progress keep-alive loop never completes")
            }
        }
    }

    #[tool(description = wake::DESCRIPTION)]
    async fn wake_when_repo_sessions_end(
        &self,
        Parameters(p): Parameters<wake::WakeWhenRepoSessionsEndParams>,
    ) -> String {
        log::debug!(
            "[project_mcp] wake_when_repo_sessions_end called: sessions={} mode={:?} check_in_after_minutes={}",
            p.repo_session_ids.len(),
            p.mode,
            p.check_in_after_minutes,
        );
        // Store transactions and a read of the preferences file, none of it
        // async. The launch-resume state is read before the store is, as a
        // wake-up pass reads it (`session_wakeups::pass::run_pass`).
        self.blocking(move |handler| {
            let gate = crate::launch_resume::answer_gate(&handler.app_handle);
            let reply = wake::wake_when_repo_sessions_end(
                &handler.store,
                &gate,
                &handler.parent_session_id,
                p,
                crate::store::now_timestamp(),
            );
            if reply.is_ok() {
                crate::session_wakeups::changed::emit_changed(
                    &handler.app_handle,
                    &handler.store,
                    &handler.parent_session_id,
                );
            }
            reply
        })
        .await
        .and_then(|reply| reply)
        .map_or_else(|error| error, |reply| reply.to_string())
    }

    #[tool(
        description = "Abort a repo session started by `start_repo_session` when the user wants the session stopped. Cancellation is best used when the user wants to go down a different path rather than when you are surprised at how long the session is taking. Work toward a different goal gets a new repo session rather than a redirected one. Cancels either the queued item or the running session behind the opaque `repo_session_id`."
    )]
    async fn cancel_repo_session(
        &self,
        Parameters(p): Parameters<CancelRepoSessionParams>,
    ) -> String {
        let handle = match Self::decode_repo_session_handle(&p.repo_session_id) {
            Ok(handle) => handle,
            Err(e) => return e,
        };

        // The cancel is all store writes and registry calls; none of it
        // waits on anything async.
        self.blocking(move |handler| handler.cancel_repo_session_now(&p.repo_session_id, &handle))
            .await
            .unwrap_or_else(|e| e)
    }

    #[tool(
        description = "Send a follow-up message to a repo session started by `start_repo_session`, only to keep it on course toward the goal it already has: a correction mid-run, the answer to a question it raised, or a retry or fix of a failed, cancelled, or unsatisfactory result for that same outcome. Do not use it to hand the session new work: each repo session is one artifact with one goal, not an ongoing worker, so a next step, a follow-up note, another commit, a review of a commit, or applying review feedback as a new commit each needs a new `start_repo_session`, even in the same repo — earlier notes and artifacts are already in the branch history of new sessions in the same repo, where hashtag references can point to them. A running session receives the message within seconds without being stopped, so its work so far is kept; a completed, cancelled, failed, or paused session is resumed with the message as its next instruction. Do not resume a paused session that Staged held back because a tool call may have been running until the state of its work has been checked (see `wait_for_repo_session`). A session that has not started yet cannot take a message — wait for it to run, or cancel it and start a new one. An independent commit session that has implemented and has yet to land its commits is different: a message for it is kept and goes with the request to land, and if its landing was stopped or failed it goes back on the queue to land again. One whose commits have landed is not resumed where it stopped either: it starts again in the same conversation, in a new private worktree at the branch's current tip, and what it commits then is landed like the first time. It needs one of the branch's parallel slots for that, so the message is not delivered while the branch already has its limit of sessions working in parallel. When correcting or retrying the session's own goal and its work so far is still wanted, prefer this over cancelling and starting over. Returns the session's current state together with how the message was delivered, or why it was not. The activity's last user-message time is when the session's agent most recently received any user message — the original instructions included, not only this one — so to confirm this message landed, compare it with the time you made this call."
    )]
    async fn continue_repo_session(
        &self,
        Parameters(p): Parameters<ContinueRepoSessionParams>,
    ) -> String {
        let handle = match Self::decode_repo_session_handle(&p.repo_session_id) {
            Ok(handle) => handle,
            Err(e) => return e,
        };
        log::debug!(
            "[project_mcp] continue_repo_session called: session={} message_chars={}",
            handle.session_id,
            p.message.chars().count()
        );

        // Repo sessions are not project sessions, so the resume never hands
        // these to the run; `resume_session_for_store` just needs values.
        let action_executor = self
            .action_executor
            .clone()
            .unwrap_or_else(|| Arc::new(ActionExecutor::new()));
        let action_registry = self
            .action_registry
            .clone()
            .unwrap_or_else(|| Arc::new(ActionRegistry::new()));
        let outcome = match crate::session_commands::continue_session_for_store(
            Arc::clone(&self.store),
            Arc::clone(&self.registry),
            action_executor,
            action_registry,
            self.app_handle.clone(),
            handle.session_id.clone(),
            p.message,
            Vec::new(),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(e) => return format!("Error continuing repo session: {e}"),
        };

        let repo_session_id = p.repo_session_id;
        match self
            .blocking(move |handler| {
                // As in `start_repo_session`: a Stop of this project session
                // that arrived while the message was being delivered may
                // have found the repo session ended, and it is running
                // again now. The payload below reports what this leaves,
                // which is the session's state as it is, whether or not
                // the cancel went through.
                if let Err(e) = handler.cancel_if_parent_stopped(&handle.session_id) {
                    log::error!(
                        "[project_mcp] repo session {} of stopped project session {} could \
                         not be cancelled after it was continued: {e}",
                        handle.session_id,
                        handler.parent_session_id
                    );
                }
                Self::continue_repo_session_payload(
                    &handler.store,
                    &repo_session_id,
                    &handle,
                    &outcome,
                )
            })
            .await
            .and_then(|payload| payload)
        {
            Ok(payload) => payload.to_string(),
            Err(e) => e,
        }
    }

    #[tool(
        description = "Add a GitHub repository to the current project. Use this when the task requires a repository that isn't yet in the project. Returns once the repository worktree is ready; any setup actions then run in the background."
    )]
    async fn add_project_repo(&self, Parameters(p): Parameters<AddProjectRepoParams>) -> String {
        log::debug!(
            "[project_mcp] add_project_repo called: github_repo={:?} branch_name={:?} subpath={:?} base_branch={:?}",
            p.github_repo,
            p.branch_name,
            p.subpath,
            p.base_branch,
        );

        // If no subpath was provided, check whether the repo is a monorepo.
        // Monorepos require a subpath to identify which service/package to use.
        if p.subpath.is_none() {
            let repo_slug = p.github_repo.clone();
            let monorepo_result = tauri::async_runtime::spawn_blocking(move || {
                crate::git::check_monorepo_modules(&repo_slug)
            })
            .await;

            match monorepo_result {
                Ok(Ok(module_count)) if crate::project_commands::is_monorepo(module_count) => {
                    return format!(
                        "Error: '{}' appears to be a monorepo ({} modules in MODULES.yaml). \
                         You must provide a `subpath` pointing to the root of the specific \
                         service or package you want to add (e.g. \"packages/api\" or \
                         \"services/auth\"). Re-call this tool with the appropriate subpath.",
                        p.github_repo, module_count
                    );
                }
                Ok(Err(e)) => {
                    log::warn!(
                        "[project_mcp] monorepo check failed for {}: {e}",
                        p.github_repo
                    );
                }
                Err(e) => {
                    log::warn!("[project_mcp] monorepo check task panicked: {e}");
                }
                Ok(Ok(_)) => {} // too few modules to be a monorepo
            }
        }

        // Detect fork repos: if the provided github_repo is a fork, use the
        // parent (upstream) repo for cloning/API calls and record the fork as
        // the new branch's head_repo so the UI displays the correct source.
        let (effective_repo, head_repo) = {
            let slug = p.github_repo.clone();
            match tauri::async_runtime::spawn_blocking(move || {
                crate::git::github::get_parent_repo(&slug)
            })
            .await
            {
                Ok(Ok(Some(parent))) => {
                    log::info!(
                        "[project_mcp] detected fork: {} -> parent {}",
                        p.github_repo,
                        parent
                    );
                    (parent, Some(p.github_repo.clone()))
                }
                Ok(Ok(None)) => (p.github_repo.clone(), None),
                Ok(Err(e)) => {
                    log::warn!(
                        "[project_mcp] failed to check if {} is a fork: {e}",
                        p.github_repo
                    );
                    (p.github_repo.clone(), None)
                }
                Err(e) => {
                    log::warn!("[project_mcp] fork check task panicked: {e}");
                    (p.github_repo.clone(), None)
                }
            }
        };

        let github_repo = effective_repo.clone();
        let repo = match crate::project_commands::add_project_repo_impl(
            Arc::clone(&self.store),
            self.project_id.clone(),
            effective_repo,
            p.branch_name,
            p.subpath,
            None,
            p.reason,
            None,
            p.base_branch,
            head_repo,
            // The tool's own contract: a branch name that clashes is not
            // refused here, and the setup it runs inline reports the outcome.
            false,
        )
        .await
        {
            Ok(added) => added.repo,
            Err(e) => return format!("Error adding repo: {e}"),
        };

        // Notify the UI so the repo appears immediately
        crate::web_server::emit_to_all(
            &self.app_handle,
            "project-setup-progress",
            self.project_id.clone(),
        );

        // Find the branch that was just created for this repo
        let branches = self
            .blocking(|handler| handler.store.list_branches_for_project(&handler.project_id))
            .await;
        let branch = match branches {
            Ok(Ok(branches)) => branches
                .into_iter()
                .find(|b| b.project_repo_id.as_deref() == Some(repo.id.as_str())),
            Ok(Err(e)) => return format!("Error listing branches after adding repo: {e}"),
            Err(e) => return e,
        };

        let branch = match branch {
            Some(b) => b,
            None => {
                // Repo was added but no branch found — return partial success
                log::warn!(
                    "[project_mcp] add_project_repo: no branch found for repo {} after creation",
                    github_repo
                );
                return format!("Added repository {github_repo} to project (no branch found)");
            }
        };

        // For local branches, set up the git worktree
        if branch.workspace_name.is_none() {
            log::debug!(
                "[project_mcp] add_project_repo: setting up worktree for branch {}",
                branch.branch_name
            );
            let branch_id = branch.id.clone();
            let store = Arc::clone(&self.store);
            let app_handle = self.app_handle.clone();
            let worktree_result = tauri::async_runtime::spawn_blocking(move || {
                // We need to run the worktree setup synchronously
                // Reuse the core logic from branches::setup_worktree
                crate::branches::setup_worktree_sync(&store, &branch_id, &app_handle)
            })
            .await;

            match worktree_result {
                Ok(Ok(path)) => {
                    log::debug!("[project_mcp] add_project_repo: worktree ready at {}", path);
                    // Notify UI that the worktree is ready so branch state updates
                    crate::web_server::emit_to_all(
                        &self.app_handle,
                        "project-setup-progress",
                        self.project_id.clone(),
                    );
                }
                Ok(Err(e)) => {
                    log::warn!(
                        "[project_mcp] add_project_repo: worktree setup failed (continuing): {e}"
                    );
                    // Don't abort — return the repo even if worktree setup failed
                    return format!(
                        "Added repository {github_repo} to project (worktree setup failed: {e})"
                    );
                }
                Err(e) => {
                    log::warn!(
                        "[project_mcp] add_project_repo: worktree task panicked (continuing): {e}"
                    );
                    return format!(
                        "Added repository {github_repo} to project (worktree task error: {e})"
                    );
                }
            }

            // Prerun waits out any in-flight action detection and then runs
            // each setup action to completion — minutes, against an MCP
            // client's request timeout. Nothing in the reply derives from it,
            // so the whole tail is detached. Structurally this is now the
            // Tauri `add_project_repo` command's spawned setup task.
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
                            "project_mcp add_project_repo",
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
                        "[project_mcp] add_project_repo: no action executor available, skipping prerun actions"
                    );
                }
            });

            // The reply is the agent's whole account of what just happened, so
            // it only promises setup actions when the task above can actually
            // run them. Whether the executor is there is known right here,
            // synchronously — the task's other way out (losing the one-shot
            // setup claim) isn't, but the branch was created moments ago by
            // this call, so nothing else has had it to claim.
            return worktree_ready_reply(
                &github_repo,
                self.action_executor.is_some() && self.action_registry.is_some(),
            );
        }

        format!("Added repository {github_repo} to project")
    }
}

/// `start_repo_session`'s answer when the user stopped the project session
/// while the call was being served. The repo session it had queued is
/// cancelled, like the ones the Stop found.
const STOPPED_BEFORE_START: &str = "Error: this project session was stopped, so the repo \
    session was cancelled before it started.";

/// `start_repo_session`'s answer when the user stopped the project session
/// while the call was being served and the repo session it had queued could
/// not be cancelled. The row is still `queued`: this call does not start it,
/// and the next thing to move its branch's queue will. The reply gives the
/// handle, which is the only way the agent has to cancel it.
fn stopped_but_still_queued(repo_session_id: &str) -> String {
    format!(
        "Error: this project session was stopped, but the repo session it had just queued \
         could not be cancelled and is still queued. It will start when its branch's queue \
         next moves. Its repo_session_id is {repo_session_id}: cancel it with \
         cancel_repo_session({{\"repo_session_id\":\"{repo_session_id}\"}})."
    )
}

/// What `start_repo_session`'s reply tells the agent to do next with the
/// handle it was given: wait briefly for a session that will end soon, ask
/// to be woken for one that will not.
fn start_repo_session_next_step(repo_session_id: &str) -> String {
    format!(
        "Repo session enqueued. If you expect it to end within a few minutes, wait with \
         wait_for_repo_session({{\"repo_session_id\":\"{repo_session_id}\",\"wait_for_completion_seconds\":240}}). \
         If it will take longer, call wake_when_repo_sessions_end({{\"repo_session_ids\":[\"{repo_session_id}\"]}}) \
         (with the handles of any other sessions you are waiting on), publish your note so far \
         with write_note, and end your turn: Staged starts a new turn here when the sessions end."
    )
}

/// `add_project_repo`'s reply once the worktree is on disk.
///
/// `runs_setup_actions` is whether this handler has the action executor and
/// registry its detached setup task needs; without them that task logs and
/// skips, so the reply must not claim setup actions are in flight.
fn worktree_ready_reply(github_repo: &str, runs_setup_actions: bool) -> String {
    if runs_setup_actions {
        format!(
            "Added repository {github_repo} to project — the worktree is ready; setup actions are running in the background"
        )
    } else {
        format!("Added repository {github_repo} to project — the worktree is ready")
    }
}

#[tool_handler]
impl ServerHandler for ProjectToolsHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

/// Start the local MCP HTTP server for a project session.
///
/// The server runs on the shared runtime (see [`crate::mcp_http_server`])
/// until the returned guard is dropped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_project_mcp_server(
    project_id: String,
    store: Arc<Store>,
    registry: Arc<SessionRegistry>,
    app_handle: AppHandle,
    action_executor: Option<Arc<ActionExecutor>>,
    action_registry: Option<Arc<ActionRegistry>>,
    provider: Option<String>,
    acp_config_selection: Option<AcpConfigSelection>,
    parent_project_note_id: Option<String>,
    parent_session_id: String,
    turn: TurnCancellation,
) -> Result<McpHttpServer, String> {
    let handler = ProjectToolsHandler::new(
        project_id,
        store,
        registry,
        app_handle,
        action_executor,
        action_registry,
        provider,
        acp_config_selection,
        parent_project_note_id,
        parent_session_id,
        turn,
    );
    let project_id = handler.project_id.clone();
    let server = serve_mcp("project_mcp", move || handler.clone())?;
    log::debug!(
        "[project_mcp] serving project {project_id} on port {}",
        server.port()
    );
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::{
        build_repo_note_stub, build_repo_session_stub, comment_line_range,
        inherited_acp_config_selection, start_repo_session_next_step, worktree_ready_reply,
        ProjectToolsHandler, RepoArtifactKind, RepoSessionHandle,
        REPO_SESSION_ACTIVITY_PREVIEW_MAX_CHARS,
    };
    use crate::git::Span;
    use crate::session_commands::CommitMode;
    use crate::session_runner::SessionRegistry;
    use crate::store::{
        AcpConfigSelection, AcpConfigValueSelection, Branch, MessageRole, Project, ProjectNote,
        Session, SessionMessage, SessionStatus, Store,
    };
    use acp_client::{SteerError, SteerOutcome, TurnControlHandle};
    use std::path::Path;
    use std::sync::Arc;

    #[test]
    fn comment_line_range_reports_one_indexed_inclusive_lines() {
        // Stored spans are 0-indexed with an exclusive end, so lines 11..=15
        // of the file are stored as 10..15.
        assert_eq!(comment_line_range(Span::new(10, 15)), (11, 15));
        // Single-line comment.
        assert_eq!(comment_line_range(Span::new(10, 11)), (11, 11));
        // Empty span: collapse onto the line it anchors to.
        assert_eq!(comment_line_range(Span::new(10, 10)), (11, 11));
        // First line of the file.
        assert_eq!(comment_line_range(Span::new(0, 1)), (1, 1));
    }

    #[test]
    fn inherited_acp_config_selection_follows_the_inherited_provider_only() {
        let selection = AcpConfigSelection {
            model: Some(AcpConfigValueSelection {
                config_id: "model".to_string(),
                value_id: "claude-opus-5".to_string(),
                label: None,
            }),
            effort: None,
        };

        // The session runs on the parent's own provider: selection inherited.
        assert_eq!(
            inherited_acp_config_selection(Some("claude"), Some("claude"), Some(&selection)),
            Some(selection.clone())
        );

        // Review provider resolution fell back to a different agent: the
        // parent's config/value IDs don't exist there, so no selection.
        assert_eq!(
            inherited_acp_config_selection(Some("codex"), Some("claude"), Some(&selection)),
            None
        );

        // No inherited provider to compare against (the review resolved the
        // preferred provider instead): the selection's provider is unknown,
        // so it is dropped rather than risked on the resolved agent.
        assert_eq!(
            inherited_acp_config_selection(None, Some("claude"), Some(&selection)),
            None
        );

        // Non-review outcomes pass the inherited provider through unchanged,
        // including when it is absent.
        assert_eq!(
            inherited_acp_config_selection(None, None, Some(&selection)),
            Some(selection)
        );

        assert_eq!(
            inherited_acp_config_selection(Some("claude"), Some("claude"), None),
            None
        );
    }

    #[test]
    fn worktree_ready_reply_only_promises_setup_actions_when_they_can_run() {
        let with_executor = worktree_ready_reply("block/staged", true);
        assert!(
            with_executor.contains("setup actions are running in the background"),
            "unexpected reply: {with_executor}"
        );

        let without_executor = worktree_ready_reply("block/staged", false);
        assert!(
            !without_executor.contains("setup actions"),
            "reply must not promise setup actions with no executor: {without_executor}"
        );
        assert!(
            without_executor.contains("block/staged") && without_executor.contains("worktree"),
            "unexpected reply: {without_executor}"
        );
    }

    #[test]
    fn child_note_stub_attaches_to_parent_and_hides_from_timeline() {
        let store = Store::in_memory().unwrap();
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();
        let parent = ProjectNote::new(&project.id, "Parent", "aggregated");
        store.create_project_note(&parent).unwrap();

        // A `child_note` outcome with a parent in scope attaches to that parent.
        let note = build_repo_note_stub(
            &branch.id,
            "investigate the auth module",
            "session-child",
            Some(&parent.id),
        );
        assert_eq!(
            note.parent_project_note_id.as_deref(),
            Some(parent.id.as_str())
        );
        store.create_note(&note).unwrap();

        // Returned by the dedicated parent-note query...
        let children = store.list_child_notes(&parent.id).unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id, note.id);
        // ...but excluded from the repo's visible timeline.
        assert!(store.list_notes_for_branch(&branch.id).unwrap().is_empty());
        // Agent branch history still sees it, so `#note:<id>` citations resolve.
        let history = store.list_all_notes_for_branch(&branch.id).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, note.id);
    }

    #[test]
    fn child_note_stub_without_parent_is_detached() {
        let store = Store::in_memory().unwrap();
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();

        // No parent in scope (e.g. a non-project session): fall back to a plain
        // detached note that is visible in the timeline.
        let note = build_repo_note_stub(&branch.id, "write a note", "session-detached", None);
        assert!(note.parent_project_note_id.is_none());
        store.create_note(&note).unwrap();

        let timeline = store.list_notes_for_branch(&branch.id).unwrap();
        assert_eq!(timeline.len(), 1);
        assert_eq!(timeline[0].id, note.id);
        assert!(store.list_child_notes(&note.id).unwrap().is_empty());
    }

    #[test]
    fn repo_session_stub_records_the_parent_project_session() {
        let store = Store::in_memory().unwrap();
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let branch = Branch::new(&project.id, "feature", "main");
        store.create_branch(&branch).unwrap();
        let parent = Session::new_running("plan the work", Path::new("/tmp"));
        store.create_session(&parent).unwrap();

        // Every outcome shares this one stub, so the parent link lands on the
        // queued row before any artifact is created.
        let session = build_repo_session_stub(
            "make the change",
            &branch.id,
            &parent.id,
            Some("claude"),
            None,
            CommitMode::Serial,
        );
        assert_eq!(session.independent_phase, None);
        assert_eq!(
            session.parent_session_id.as_deref(),
            Some(parent.id.as_str())
        );
        store.create_session(&session).unwrap();

        let persisted = store.get_session(&session.id).unwrap().unwrap();
        assert_eq!(
            persisted.parent_session_id.as_deref(),
            Some(parent.id.as_str())
        );
        assert_eq!(persisted.branch_id.as_deref(), Some(branch.id.as_str()));
        assert_eq!(persisted.provider.as_deref(), Some("claude"));

        // A commit outcome's stub artifact is what ties the child to its repo;
        // once running, the parent can see it in flight.
        store
            .create_commit(&crate::store::Commit::new_pending(&branch.id).with_session(&session.id))
            .unwrap();
        store.transition_queued_to_running(&session.id).unwrap();
        let children = store.list_active_child_sessions(&parent.id).unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].session_id, session.id);
        assert_eq!(children[0].session_type, "commit");
    }

    #[test]
    fn repo_session_handles_round_trip() {
        let encoded = ProjectToolsHandler::encode_repo_session_handle(
            "session-123",
            RepoArtifactKind::Commit,
            "commit-456",
        )
        .expect("handle should encode");
        let decoded = ProjectToolsHandler::decode_repo_session_handle(&encoded)
            .expect("handle should decode");

        assert_eq!(decoded.session_id, "session-123");
        assert!(matches!(decoded.artifact_kind, RepoArtifactKind::Commit));
        assert_eq!(decoded.artifact_id, "commit-456");
    }

    #[test]
    fn review_repo_session_handles_round_trip() {
        let encoded = ProjectToolsHandler::encode_repo_session_handle(
            "session-123",
            RepoArtifactKind::Review,
            "review-789",
        )
        .expect("handle should encode");
        let decoded = ProjectToolsHandler::decode_repo_session_handle(&encoded)
            .expect("handle should decode");

        assert_eq!(decoded.session_id, "session-123");
        assert!(matches!(decoded.artifact_kind, RepoArtifactKind::Review));
        assert_eq!(decoded.artifact_id, "review-789");
    }

    #[test]
    fn repo_session_handles_reject_invalid_prefix() {
        let err = ProjectToolsHandler::decode_repo_session_handle("session-123")
            .expect_err("invalid handle should fail");
        assert!(err.contains("Invalid repo_session_id"));
    }

    #[test]
    fn repo_session_activity_summarizes_recent_messages() {
        let mut session = Session::new_running("make progress", Path::new("/tmp"));
        session.created_at = 100;
        session.updated_at = 105;

        let messages = vec![
            SessionMessage {
                id: 1,
                session_id: session.id.clone(),
                role: MessageRole::User,
                content: "start".to_string(),
                created_at: 106,
                image_ids: vec![],
                acp: Default::default(),
            },
            SessionMessage {
                id: 2,
                session_id: session.id.clone(),
                role: MessageRole::Assistant,
                content: "Working\nthrough   change".to_string(),
                created_at: 107,
                image_ids: vec![],
                acp: Default::default(),
            },
            SessionMessage {
                id: 3,
                session_id: session.id.clone(),
                role: MessageRole::ToolCall,
                content: "cargo test".to_string(),
                created_at: 108,
                image_ids: vec![],
                acp: Default::default(),
            },
            SessionMessage {
                id: 4,
                session_id: session.id.clone(),
                role: MessageRole::ToolResult,
                content: "tests still running\n123".to_string(),
                created_at: 109,
                image_ids: vec![],
                acp: Default::default(),
            },
        ];

        let activity = ProjectToolsHandler::summarize_session_activity(&session, &messages);

        assert_eq!(activity.last_activity_at, Some(109));
        assert_eq!(activity.last_user_message_at, Some(106));
        assert_eq!(activity.counts.assistant_messages, 1);
        assert_eq!(activity.counts.tool_calls, 1);
        assert_eq!(activity.counts.tool_results, 1);

        let last_message = activity.last_message.expect("last message");
        assert_eq!(last_message.role, "tool_result");
        assert_eq!(last_message.created_at, 109);
        assert_eq!(last_message.preview, "tests still running 123");

        let last_tool_call = activity.last_tool_call.expect("last tool call");
        assert_eq!(last_tool_call.created_at, 108);
        assert_eq!(last_tool_call.preview, "cargo test");

        let last_tool_result = activity.last_tool_result.expect("last tool result");
        assert_eq!(last_tool_result.created_at, 109);
        assert_eq!(last_tool_result.preview, "tests still running 123");
    }

    #[test]
    fn repo_session_activity_uses_session_timestamp_without_messages() {
        let mut session = Session::new_running("queued work", Path::new("/tmp"));
        session.created_at = 100;
        session.updated_at = 150;

        let activity = ProjectToolsHandler::summarize_session_activity(&session, &[]);

        assert_eq!(activity.last_activity_at, Some(150));
        assert!(activity.last_message.is_none());
        assert!(activity.last_tool_call.is_none());
        assert!(activity.last_tool_result.is_none());
        assert_eq!(activity.counts.assistant_messages, 0);
        assert_eq!(activity.counts.tool_calls, 0);
        assert_eq!(activity.counts.tool_results, 0);
    }

    #[test]
    fn repo_session_activity_preview_is_bounded() {
        let content = "x".repeat(REPO_SESSION_ACTIVITY_PREVIEW_MAX_CHARS + 1);
        let preview = ProjectToolsHandler::activity_preview(&content);

        assert_eq!(
            preview.chars().count(),
            REPO_SESSION_ACTIVITY_PREVIEW_MAX_CHARS + 3
        );
        assert!(preview.ends_with("..."));
    }

    #[test]
    fn start_repo_session_description_lists_all_outcomes() {
        let router = ProjectToolsHandler::tool_router();
        let start_description = router
            .get("start_repo_session")
            .and_then(|tool| tool.description.as_deref())
            .expect("start tool description");

        assert!(start_description.contains("note_in_repo"));
        assert!(start_description.contains("\"commit\""));
        assert!(start_description.contains("code_review"));
        assert!(start_description.contains("AI code review"));
    }

    /// A wait holds the turn open, so it is for a session about to end. The
    /// description and the reply that hands out the handle both name the
    /// tool for anything longer, and the reply spells out both calls with
    /// the handle filled in.
    #[test]
    fn a_long_wait_is_sent_to_the_wake_up_tool() {
        let router = ProjectToolsHandler::tool_router();
        let wait = router
            .get("wait_for_repo_session")
            .and_then(|tool| tool.description.as_deref())
            .expect("wait tool description");

        assert!(wait.contains("when you expect the session to end within a few minutes"));
        assert!(wait.contains("a session that has ended, for which it returns at once"));
        assert!(wait.contains("A longer wait belongs to `wake_when_repo_sessions_end`"));
        assert!(wait.contains("instead of waiting here more than a few times"));
        // A short call may still be repeated for a session that is close.
        assert!(wait.contains("repeat the wait if the session is still"));
        assert!(
            router.get("wake_when_repo_sessions_end").is_some(),
            "the tool the description names is offered"
        );

        let next = start_repo_session_next_step("repo_session_abc");
        assert!(next.contains(
            "wait_for_repo_session({\"repo_session_id\":\"repo_session_abc\",\"wait_for_completion_seconds\":240})"
        ));
        assert!(next.contains(
            "wake_when_repo_sessions_end({\"repo_session_ids\":[\"repo_session_abc\"]})"
        ));
        assert!(next.contains("publish your note so far with write_note, and end your turn"));
        assert!(next.contains("Staged starts a new turn here when the sessions end"));
    }

    /// Each repo session is one artifact with one goal, so the tool
    /// descriptions must send new work — even a direct follow-on in the same
    /// repo — to a new `start_repo_session` rather than an existing session.
    #[test]
    fn repo_session_tool_descriptions_scope_each_session_to_one_goal() {
        let router = ProjectToolsHandler::tool_router();
        let description = |name: &str| {
            router
                .get(name)
                .and_then(|tool| tool.description.as_deref())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| panic!("{name} description"))
        };
        let start = description("start_repo_session");
        let wait = description("wait_for_repo_session");
        let cancel = description("cancel_repo_session");

        assert!(start.contains("one goal and one outcome, not an ongoing worker"));
        assert!(start.contains("start a new session for every new piece of work"));
        assert!(start.contains("even in the same repo"));
        assert!(start.contains("applying review feedback as a new commit"));
        // A child note stays out of the repo's visible timeline, so a repo
        // session is not described as an artifact "on the timeline".
        assert!(!start.contains("artifact on the timeline"));
        // Earlier work reaches a new session through the branch history of
        // that repo only; a hashtag reference does not carry it elsewhere.
        assert!(start.contains("already in the branch history of new sessions in the same repo"));
        assert!(start.contains("point to them with hashtag references"));
        assert!(!start.contains("visible to the new session through hashtag references"));
        // A session that stopped to ask a question reports `completed`, so
        // the wait description must still allow answering it.
        assert!(wait.contains(
            "follow up with `continue_repo_session` only to answer a question it ended on or to fix that outcome"
        ));
        assert!(!wait.contains("only to fix that outcome"));
        assert!(wait.contains("start a new repo session for whatever comes next"));
        assert!(wait.contains(
            "A landed session that is continued goes through the phases again from `implementing`"
        ));
        assert!(cancel.contains("Work toward a different goal gets a new repo session"));
    }

    /// The `input_schema` description of `field` on `tool`, which reaches the
    /// agent alongside the tool description.
    fn schema_property_description(tool: &str, field: &str) -> String {
        ProjectToolsHandler::tool_router()
            .get(tool)
            .and_then(|tool| {
                tool.input_schema
                    .get("properties")?
                    .get(field)?
                    .get("description")?
                    .as_str()
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| panic!("{tool}.{field} description"))
    }

    /// The parameter docs carry the same one-goal scoping as the tool
    /// descriptions, so neither can reintroduce handing a session new work.
    /// Doc-comment lines reach the schema joined by `\n`, so each phrase
    /// checked here sits on one source line.
    #[test]
    fn repo_session_param_docs_scope_each_session_to_one_goal() {
        let instructions = schema_property_description("start_repo_session", "instructions");
        let message = schema_property_description("continue_repo_session", "message");

        assert!(
            instructions.contains("stating this session's one goal"),
            "instructions must state one goal: {instructions}"
        );
        assert!(
            instructions.contains("created for this repo are available to the session"),
            "instructions must scope earlier notes to the repo: {instructions}"
        );
        assert!(
            instructions.contains("rather than by reusing that session"),
            "instructions must rule out reuse for context: {instructions}"
        );
        assert!(
            message.contains("already has: a correction"),
            "message must keep to the session's goal: {message}"
        );
        assert!(
            message.contains("Not new work"),
            "message must rule out new work: {message}"
        );
        assert!(
            !message.contains("its next step"),
            "message must not invite a next step: {message}"
        );
    }

    #[test]
    fn start_repo_session_schema_lets_review_instructions_stay_empty() {
        let instructions = schema_property_description("start_repo_session", "instructions");

        assert!(
            instructions.contains("code_review"),
            "instructions must explain the review outcome: {instructions}"
        );
        assert!(
            instructions.contains("leave this empty"),
            "instructions must say a standard review needs none: {instructions}"
        );
    }

    /// The tool's cancel is the shared one, [`cancel::cancel_repo_session`],
    /// which a user's Stop of the project session runs for each of its repo
    /// sessions too. What it does to a queued, running, starting, paused or
    /// ended session is tested there, under the mock runtime (a paused
    /// child, which neither the queued transition nor the registry can
    /// cancel, among them). That the tool reaches it (through
    /// `cancel_repo_session_now`, its blocking-pool body) is pinned by
    /// source text, because the handler holds a concrete app handle and
    /// cannot be driven under the mock runtime.
    #[test]
    fn cancel_repo_session_cancels_through_the_shared_body() {
        let source = include_str!("project_mcp.rs");
        let start = "fn cancel_repo_session_now(";
        let body = &source[source.find(start).expect(start)..];
        let end = "fn cancel_if_parent_stopped(";
        let body = &body[..body.find(end).expect(end)];
        assert!(
            body.contains("cancel::cancel_repo_session("),
            "`cancel_repo_session` must cancel through the shared body: {body}"
        );
    }

    /// A Stop of the project session cancels the repo sessions it finds. A
    /// call the stopped turn had already made can start one after that, so
    /// the two tools that start a repo session's turn ask, once they have,
    /// whether their project session's turn was stopped, and cancel what
    /// they started. They ask the turn they are served for, which answers
    /// after its registry entry is gone (`cancel::parent_stop_requested`
    /// says why that closes the gap). Pinned by source text for the same
    /// reason as above: `start_repo_session` asks after its rows are
    /// written and before the queue is kicked, and `continue_repo_session`
    /// after the message is delivered and before it reports the session's
    /// state.
    #[test]
    fn the_tools_cancel_what_they_start_for_a_stopped_project_session() {
        let source = include_str!("project_mcp.rs");
        let between = |from: &str, to: &str| {
            let rest = &source[source.find(from).expect(from)..];
            &rest[..rest.find(to).expect(to)]
        };
        let position = |body: &str, needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("no `{needle}` in {body}"))
        };

        let start = between(
            "async fn start_repo_session(",
            "async fn wait_for_repo_session(",
        );
        let asked = position(start, "handler.cancel_if_parent_stopped(");
        assert!(position(start, "handler.create_repo_session_rows(") < asked);
        assert!(asked < position(start, "crate::session_queue::kick("));

        let resume = between(
            "async fn continue_repo_session(",
            "async fn add_project_repo(",
        );
        let asked = position(resume, "handler.cancel_if_parent_stopped(");
        assert!(position(resume, "continue_session_for_store(") < asked);
        assert!(asked < position(resume, "Self::continue_repo_session_payload("));

        let asks = between("fn cancel_if_parent_stopped(", "fn resolve_repo_target(");
        for needle in [
            "cancel::parent_stop_requested(&self.turn)",
            "cancel::cancel_repo_session(",
        ] {
            assert!(asks.contains(needle), "no `{needle}` in {asks}");
        }
        // The registry's entry for the project session's id does not last
        // as long as a tool call can: the question is not put to it.
        assert!(
            !asks.contains("cancellation_completion_reason"),
            "the stop must be read from the turn, not the registry entry: {asks}"
        );
    }

    /// What `start_repo_session` says about a repo session it queued for a
    /// stopped project session has to match the row. The check reports
    /// whether its cancel went through (`Result<bool, String>`: not
    /// stopped, stopped and cancelled, stopped and still there), trying a
    /// failed cancel once more before it gives up. A stopped session's row
    /// is never kicked, cancelled or not: both arms return before the
    /// queue is asked to start it. Only the cancelled arm says the session
    /// was cancelled; the other names the handle and says it is still
    /// queued. Pinned by source text, like the checks above.
    #[test]
    fn start_repo_session_reports_a_stopped_sessions_cancel_as_it_went() {
        let source = include_str!("project_mcp.rs");
        let between = |from: &str, to: &str| {
            let rest = &source[source.find(from).expect(from)..];
            &rest[..rest.find(to).expect(to)]
        };
        let position = |body: &str, needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("no `{needle}` in {body}"))
        };

        let check = between("fn cancel_if_parent_stopped(", "fn resolve_repo_target(");
        assert!(
            check.starts_with(
                "fn cancel_if_parent_stopped(&self, session_id: &str) -> Result<bool, String> {"
            ),
            "the check must report whether its cancel went through: {check}"
        );
        assert_eq!(
            check.matches("cancel()").count(),
            2,
            "a failed cancel is tried once more, and only once: {check}"
        );
        assert!(position(check, "cancel()") < position(check, ".or_else("));
        assert!(
            check.contains(".map(|()| true)"),
            "`true` must be the answer of a cancel that went through: {check}"
        );

        let start = between(
            "async fn start_repo_session(",
            "async fn wait_for_repo_session(",
        );
        let outcome = position(start, "match stopped {");
        let kick = position(start, "crate::session_queue::kick(");
        assert!(position(start, "handler.cancel_if_parent_stopped(") < outcome);
        assert!(outcome < kick);
        let arms = &start[outcome..kick];
        let cancelled = position(arms, "Ok(true) => return STOPPED_BEFORE_START.to_string(),");
        let failed = position(arms, "Err(e) => {");
        assert!(position(arms, "Ok(false) => {}") < cancelled);
        assert!(cancelled < failed);
        let failed = &arms[failed..];
        assert!(position(failed, "log::error!(") < position(failed, "return "));
        assert!(
            failed.contains("return stopped_but_still_queued(&repo_session_id);"),
            "a failed cancel must be reported as one, before the kick: {failed}"
        );
        assert!(
            !failed.contains("STOPPED_BEFORE_START"),
            "a failed cancel must not be reported as a cancel: {failed}"
        );

        let reply = super::stopped_but_still_queued("handle-1");
        assert!(reply.starts_with("Error: "), "{reply}");
        assert!(reply.contains("could not be cancelled"), "{reply}");
        assert!(reply.contains("still queued"), "{reply}");
        assert!(
            reply.contains(r#"cancel_repo_session({"repo_session_id":"handle-1"})"#),
            "{reply}"
        );
        assert!(!super::STOPPED_BEFORE_START.contains("still queued"));
    }

    #[test]
    fn repo_session_tool_descriptions_avoid_field_names_and_explain_cancellation() {
        let router = ProjectToolsHandler::tool_router();
        let wait_description = router
            .get("wait_for_repo_session")
            .and_then(|tool| tool.description.as_deref())
            .expect("wait tool description");
        let cancel_description = router
            .get("cancel_repo_session")
            .and_then(|tool| tool.description.as_deref())
            .expect("cancel tool description");

        assert!(wait_description.contains("Returns the current state"));
        // A paused child is not finished. Staged restarts the ones its
        // scheduler still means to resume, so the parent must be told to
        // wait again for those, for either cause of the pause, and to resume
        // the rest itself: nothing else will.
        let repeat = &wait_description[wait_description
            .find("repeat the wait if the session is still")
            .expect("repeat-the-wait clause")..];
        let repeat = &repeat[..repeat.find("A `failed` session").expect("failed clause")];
        for state in ["queued", "running", "disconnected", "paused"] {
            assert!(
                repeat.contains(state),
                "the wait description must tell the parent to wait again for `{state}`: {repeat}"
            );
        }
        assert!(repeat.contains("hit a provider limit or lost its network connection"));
        assert!(repeat.contains("paused with `will_auto_resume` true"));
        assert!(repeat.contains("Staged will resume it by itself"));
        assert!(!repeat.contains("Staged resumes a paused session by itself"));
        let manual = &repeat[repeat
            .find("A paused session with `will_auto_resume` false and a `manual_resume_reason`")
            .expect("manual-resume clause")..];
        assert!(manual.contains("will not restart by itself"));
        assert!(manual.contains("the wait returns at once"));
        assert!(manual.contains("repeating the wait changes nothing"));
        // "Will not resume" covers a session Staged gave up on and one it
        // held back for safety. The parent is told which, and is offered a
        // plain resume only for the first.
        let clause = |reason: &str, next: &str| {
            let from = manual
                .find(reason)
                .unwrap_or_else(|| panic!("{reason} clause"));
            let rest = &manual[from..];
            &rest[..rest
                .find(next)
                .unwrap_or_else(|| panic!("{next} after {reason}"))]
        };
        let gave_up = clause("`gave_up_retrying`:", "`tool_call_may_have_been_running`:");
        // The description promises what was checked (the blocker found no
        // call that may have been running), not that nothing was running.
        assert!(
            gave_up.contains("found no tool call that may have been running when the turn stopped")
        );
        assert!(!gave_up.contains("nothing was running"));
        assert!(gave_up.contains("resume it with `continue_repo_session`"));
        let held_back = clause("`tool_call_may_have_been_running`:", "`no_agent_session`:");
        assert!(held_back.contains("Do not resume it blindly"));
        assert!(held_back.contains("tell the user it needs a manual resume"));
        assert!(held_back.contains(
            "resume it with `continue_repo_session` only after you have checked the state of its work yourself"
        ));
        assert!(held_back.contains("if you cannot check, tell the user"));
        assert!(
            held_back.find("tell the user it needs a manual resume")
                < held_back.find("resume it with `continue_repo_session`"),
            "handing the session to the user comes first: {held_back}"
        );
        let no_agent = clause(
            "`no_agent_session`:",
            "With `will_auto_resume` false and no",
        );
        assert!(no_agent.contains("`continue_repo_session` cannot restart it"));
        // A paused row whose bookkeeping is not written yet is undecided.
        assert!(manual.contains(
            "With `will_auto_resume` false and no `manual_resume_reason`, Staged has not decided yet: repeat the wait"
        ));
        assert!(!wait_description.contains("`activity` progress fields"));
        assert!(!wait_description.contains("`last_activity_at`"));
        assert!(!wait_description.contains("`last_tool_result`"));

        assert!(cancel_description.contains("Abort a repo session"));
        assert!(cancel_description.contains("when the user wants the session stopped"));
        assert!(cancel_description.contains("go down a different path"));
        assert!(cancel_description.contains("surprised at how long the session is taking"));
        assert!(!cancel_description.contains("strong evidence"));
        assert!(!cancel_description.contains("taking a long time"));
    }

    /// The continue tool's description has to carry the routing the parent
    /// agent must know to choose it over cancel-and-restart: a running
    /// session keeps its work, a stopped one is resumed, a queued one cannot
    /// take a message — in words, not payload field names. It must also keep
    /// the tool to the session's own goal, so new work is never sent there.
    #[test]
    fn continue_repo_session_description_explains_delivery_without_field_names() {
        let router = ProjectToolsHandler::tool_router();
        let description = router
            .get("continue_repo_session")
            .and_then(|tool| tool.description.as_deref())
            .expect("continue tool description");

        assert!(description.contains("Send a follow-up message"));
        assert!(description.contains("without being stopped"));
        assert!(description.contains("resumed with the message"));
        assert!(description.contains(
            "Do not resume a paused session that Staged held back because a tool call may have been running until the state of its work has been checked"
        ));
        assert!(description.contains("has not started yet cannot take a message"));
        assert!(description.contains("toward the goal it already has"));
        assert!(description.contains("unsatisfactory result for that same outcome"));
        assert!(description.contains("Do not use it to hand the session new work"));
        assert!(description.contains("not an ongoing worker"));
        assert!(description.contains("needs a new `start_repo_session`"));
        assert!(description.contains("in the branch history of new sessions in the same repo"));
        assert!(!description.contains("visible to new sessions through hashtag references"));
        assert!(description.contains(
            "When correcting or retrying the session's own goal and its work so far is still wanted, prefer this over cancelling"
        ));
        assert!(description.contains("compare it with the time you made this call"));
        // A landed independent session can be continued, and the agent is
        // told what that does and what can hold it.
        assert!(
            description.contains("One whose commits have landed is not resumed where it stopped")
        );
        assert!(description.contains("in a new private worktree at the branch's current tip"));
        assert!(description.contains("needs one of the branch's parallel slots"));
        assert!(!description.contains("start a new session to continue"));
        assert!(!description.contains("its next step"));
        assert!(!description.contains("whenever the session's work so far is still wanted"));
        assert!(!description.contains("`delivery`"));
        assert!(!description.contains("last_user_message_at"));
        assert!(!description.contains("injected"));
        assert!(!description.contains("interrupt"));
        assert!(!description.contains("steer"));
    }

    /// Fixture for the continue round trips: a `running` repo session with
    /// its note artifact, registered as a live session so the registry can
    /// carry a turn-control handle for it.
    struct ContinueFixture {
        store: Arc<Store>,
        registry: Arc<SessionRegistry>,
        _registration: crate::session_runner::ExternalSessionRegistration,
        session: Session,
        repo_session_id: String,
        handle: RepoSessionHandle,
    }

    impl ContinueFixture {
        fn running_note_session() -> Self {
            let store = Arc::new(Store::in_memory().unwrap());
            let project = Project::new("owner/repo");
            store.create_project(&project).unwrap();
            let branch = Branch::new(&project.id, "feature", "main");
            store.create_branch(&branch).unwrap();
            let session =
                Session::new_running("investigate", Path::new("/tmp")).with_branch(&branch.id);
            store.create_session(&session).unwrap();
            let note = crate::store::Note::new(&branch.id, "", "").with_session(&session.id);
            store.create_note(&note).unwrap();

            let registry = Arc::new(SessionRegistry::new());
            let registration = registry.register_external(&session.id);
            let repo_session_id = ProjectToolsHandler::encode_repo_session_handle(
                &session.id,
                RepoArtifactKind::Note,
                &note.id,
            )
            .unwrap();
            let handle = ProjectToolsHandler::decode_repo_session_handle(&repo_session_id).unwrap();
            Self {
                store,
                registry,
                _registration: registration,
                session,
                repo_session_id,
                handle,
            }
        }

        /// What the `continue_repo_session` tool does between decoding the
        /// handle and serialising the reply, with the resume step left out:
        /// a resume needs the app handle the tool carries, which tests cannot
        /// build, and every case here stays on the live connection anyway.
        async fn continue_with(&self, message: &str) -> serde_json::Value {
            let route = crate::session_commands::route_continue_session(
                &self.store,
                &self.registry,
                &self.session.id,
                message,
                &[],
                crate::session_commands::ContinueWaits {
                    // Long enough for a delivered message's row to be
                    // stored, as the tool's own budget is meant to be.
                    stored: std::time::Duration::from_secs(30),
                    ..crate::session_commands::ContinueWaits::uniform(
                        std::time::Duration::from_millis(200),
                    )
                },
                crate::session_commands::StoppedSessionPolicy::Resume,
            )
            .await
            .unwrap();
            let outcome = match route {
                crate::session_commands::ContinueRoute::Delivered(outcome) => outcome,
                other => panic!("a running session is reached live, got {other:?}"),
            };
            ProjectToolsHandler::continue_repo_session_payload(
                &self.store,
                &self.repo_session_id,
                &self.handle,
                &outcome,
            )
            .unwrap()
        }

        fn status(&self) -> SessionStatus {
            self.store
                .get_session(&self.session.id)
                .unwrap()
                .unwrap()
                .status
        }
    }

    /// A steered message leaves the row `running`: a parent that calls
    /// `wait_for_repo_session` next must not see a spurious terminal state
    /// (and the tool reply itself still says `running`).
    #[tokio::test(flavor = "current_thread")]
    async fn continuing_a_running_session_by_steering_never_leaves_running() {
        let f = ContinueFixture::running_note_session();
        let (turn_control, served) =
            TurnControlHandle::scripted(Ok(SteerOutcome::Injected), Ok(()));
        f.registry
            .set_turn_control_handle(&f.session.id, turn_control);

        let payload = f.continue_with("also check the tests").await;

        assert_eq!(payload["delivery"], "injected");
        assert_eq!(payload["state"], "running");
        assert!(payload.get("reason").is_none());
        assert_eq!(payload["session_id"], f.session.id);
        assert_eq!(f.status(), SessionStatus::Running);
        assert_eq!(
            *served.lock().unwrap(),
            vec!["steer:also check the tests".to_string()]
        );
    }

    /// Same when the agent refused the steer and the turn was interrupted and
    /// re-prompted on the same connection: the cancel is the turn's, not the
    /// session's, so the row stays `running`.
    #[tokio::test(flavor = "current_thread")]
    async fn continuing_a_running_session_by_interrupting_never_leaves_running() {
        let f = ContinueFixture::running_note_session();
        let (turn_control, served) = TurnControlHandle::scripted(
            Err(SteerError::Refused(
                "agent does not advertise steering".to_string(),
            )),
            Ok(()),
        );
        f.registry
            .set_turn_control_handle(&f.session.id, turn_control);

        let payload = f.continue_with("stop, different approach").await;

        assert_eq!(payload["delivery"], "interrupted_and_reprompted");
        assert_eq!(payload["state"], "running");
        assert!(payload.get("reason").is_none());
        assert_eq!(f.status(), SessionStatus::Running);
        assert_eq!(
            *served.lock().unwrap(),
            vec![
                "steer:stop, different approach".to_string(),
                "interrupt:stop, different approach".to_string(),
            ]
        );
    }

    /// The reply's last user-message time is the delivered message's own. The
    /// connection queues the message's row and answers, and the tool reads
    /// the transcript for its reply right after. Here the row cannot be
    /// stored until a held write connection is let go, after the connection
    /// has answered: the reply must wait for it, not carry the time of an
    /// earlier message (none, in this transcript).
    #[tokio::test(flavor = "current_thread")]
    async fn the_reply_to_a_steered_message_carries_that_messages_time() {
        let f = ContinueFixture::running_note_session();
        let writer: Arc<dyn acp_client::MessageWriter> = Arc::new(
            crate::agent::writer::MessageWriter::new(f.session.id.clone(), Arc::clone(&f.store)),
        );
        let (turn_control, _served) =
            TurnControlHandle::scripted_recording(Ok(SteerOutcome::Injected), Ok(()), writer);
        f.registry
            .set_turn_control_handle(&f.session.id, turn_control);

        let held = f.store.hold_connection();
        let let_go = async {
            while f.store.writes_idle() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            drop(held);
        };
        let (payload, ()) = tokio::join!(f.continue_with("also check the tests"), let_go);

        assert_eq!(payload["delivery"], "injected");
        let user_rows: Vec<SessionMessage> = f
            .store
            .get_session_messages(&f.session.id)
            .unwrap()
            .into_iter()
            .filter(|m| m.role == MessageRole::User)
            .collect();
        assert_eq!(user_rows.len(), 1, "{user_rows:#?}");
        assert_eq!(
            payload["activity"]["last_user_message_at"],
            serde_json::json!(user_rows[0].created_at)
        );
    }

    /// The tool's live half against the bridge Staged actually runs: the
    /// session's real `MessageWriter` and `Store` behind an installed
    /// `claude-agent-acp` (or `codex-acp`), its turn-control handle in the
    /// registry the way the runner registers it, and
    /// `continue_repo_session`'s routing and reply on top. Ignored by default
    /// — it spawns the bridge as the local user and calls the model.
    ///
    /// ```sh
    /// cargo test -p staged --lib continue_repo_session_live -- --ignored --nocapture --test-threads=1
    /// ```
    ///
    /// `ACP_REAL_BRIDGE` picks the provider id (`claude` by default; `goose`
    /// resolves from the login shell's `PATH` and, headless, needs
    /// `GOOSE_DISABLE_KEYRING=1` or it blocks on a Keychain prompt) and
    /// `ACP_REAL_BRIDGE_DIR` the install dir (`~/.staged/packages/bin`). The
    /// resume (`resumed`) and `queued` paths are not covered here: a resume
    /// needs the app handle the tool carries, which tests cannot build.
    async fn continue_repo_session_live(steering_disabled: bool) {
        const LONG_TURN: &str = "Count from 1 to 40 slowly. For EACH number: first run the \
            shell command `sleep 1` with your shell tool as its own separate tool call (never a \
            loop, never a script), then write that number on its own line. Keep going until 40. \
            Do not explain what you are doing.";
        const FOLLOW_UP: &str = "Stop counting right now. Run the shell command `pwd` with your \
            shell tool, then reply with exactly one line: FOLLOW-UP-DONE";

        if let Some(dir) = std::env::var_os("ACP_REAL_BRIDGE_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|home| std::path::PathBuf::from(home).join(".staged/packages/bin"))
            })
            .filter(|dir| dir.is_dir())
        {
            acp_client::set_bundled_tools_dir(dir);
        }
        let provider = std::env::var("ACP_REAL_BRIDGE").unwrap_or_else(|_| "claude".to_string());
        // Goose does not advertise steering, so the route falls through to
        // the interrupt whether or not it is forced off.
        let expected_delivery = if steering_disabled || provider == "goose" {
            "interrupted_and_reprompted"
        } else {
            "injected"
        };
        let driver = acp_client::AcpDriver::new(&provider)
            .expect("the bridge must be installed (see the test docs)")
            .with_env_snapshot(std::env::vars().collect())
            .with_background_hold(crate::session_commands::default_background_hold())
            .with_steering_disabled(steering_disabled);
        let dir = std::env::temp_dir().join(format!(
            "staged-continue-live-{}-{steering_disabled}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let f = ContinueFixture::running_note_session();
        let writer: Arc<dyn acp_client::MessageWriter> = Arc::new(
            crate::agent::writer::MessageWriter::new(f.session.id.clone(), Arc::clone(&f.store)),
        );
        let acp_store: Arc<dyn acp_client::Store> = f.store.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let messages = || f.store.get_session_messages(&f.session.id).unwrap();

        tokio::task::LocalSet::new()
            .run_until(async {
                let mut connection = driver
                    .connect(
                        &f.session.id,
                        &dir,
                        &acp_store,
                        &writer,
                        &cancel,
                        None,
                        &[],
                        None,
                    )
                    .await
                    .expect("bridge should spawn");
                // What the turn loop does right after `connect`.
                f.registry
                    .set_turn_control_handle(&f.session.id, connection.turn_control_handle());
                let settled_rx = connection.take_settled_receiver().unwrap();
                let turn =
                    tokio::task::spawn_local(
                        async move { connection.prompt(LONG_TURN, &[]).await },
                    );

                // Into the turn: wait for its first transcript row, then a
                // little longer so the agent is mid-work.
                let started = std::time::Instant::now();
                while messages().is_empty() {
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(90),
                        "the agent never started working"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                // Captured right before the continue: every row streamed so
                // far precedes the user row the connection persists.
                let rows_before = messages().len();

                let payload = f.continue_with(FOLLOW_UP).await;
                eprintln!("continue_repo_session reply: {payload:#}");
                assert_eq!(payload["delivery"], expected_delivery);
                assert_eq!(payload["state"], "running");
                assert!(payload.get("reason").is_none());
                assert_eq!(f.status(), SessionStatus::Running);
                // The row the connection persisted is what the parent sees as
                // the message having landed.
                let user_rows: Vec<SessionMessage> = messages()
                    .into_iter()
                    .filter(|m| m.role == MessageRole::User)
                    .collect();
                assert_eq!(user_rows.len(), 1, "{user_rows:#?}");
                assert_eq!(user_rows[0].content, FOLLOW_UP);
                assert_eq!(
                    payload["activity"]["last_user_message_at"],
                    serde_json::json!(user_rows[0].created_at)
                );

                let outcome = tokio::time::timeout(std::time::Duration::from_secs(240), turn)
                    .await
                    .expect("the continued turn should end")
                    .unwrap();
                assert_eq!(outcome, Ok(acp_client::AgentRunOutcome::Completed));
                // Still exactly one user row, after the interrupted work and
                // before the reply to it; the row never left `running`.
                let all = messages();
                let user_at = all
                    .iter()
                    .position(|m| m.role == MessageRole::User)
                    .unwrap();
                assert_eq!(
                    all.iter().filter(|m| m.role == MessageRole::User).count(),
                    1
                );
                assert!(
                    user_at >= rows_before,
                    "user row at {user_at}, {rows_before} rows preceded the continue: {all:#?}"
                );
                let reply: String = all[user_at + 1..]
                    .iter()
                    .filter(|m| m.role == MessageRole::Assistant)
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    reply.contains("FOLLOW-UP-DONE"),
                    "reply after the user row: {reply:?}"
                );
                assert_eq!(f.status(), SessionStatus::Running);
                for m in &all {
                    eprintln!(
                        "  {:<10} | {}",
                        m.role.as_str(),
                        m.content.replace('\n', "⏎")
                    );
                }

                cancel.cancel();
                let settled = tokio::time::timeout(std::time::Duration::from_secs(30), settled_rx)
                    .await
                    .expect("teardown after cancel")
                    .unwrap();
                eprintln!("settled: {:?} / {:?}", settled.outcome, settled.reason);
            })
            .await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "spawns the installed ACP bridge and calls the model"]
    async fn continue_repo_session_live_steers_a_running_session() {
        continue_repo_session_live(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "spawns the installed ACP bridge and calls the model"]
    async fn continue_repo_session_live_interrupts_when_steering_is_unavailable() {
        continue_repo_session_live(true).await;
    }

    /// A session in its startup window (row `running`, no connection yet)
    /// that stays that way past the wait is reported blocked with a reason,
    /// still `running`, so the parent retries rather than restarting it.
    #[tokio::test(flavor = "current_thread")]
    async fn continuing_a_starting_session_reports_blocked_with_a_reason() {
        let f = ContinueFixture::running_note_session();

        let payload = f.continue_with("hello?").await;

        assert_eq!(payload["delivery"], "blocked");
        assert_eq!(payload["state"], "running");
        assert!(payload["reason"]
            .as_str()
            .unwrap()
            .contains("still starting"));
        assert_eq!(f.status(), SessionStatus::Running);
    }

    /// A child whose remote agent died under it must not look like it is
    /// still running: the parent sees it failed, and why.
    #[test]
    fn a_child_whose_remote_agent_was_lost_reports_failed_with_the_cause() {
        use crate::store::{CompletionReason, Session, SessionStatus, Store};

        let store = Store::in_memory().unwrap();
        let session = Session::new_running("fix the flake", std::path::Path::new("/tmp"));
        store.create_session(&session).unwrap();
        let error = "Remote agent lost: bloxlet reports the agent process (command 27101663) \
                     as failed: bloxlet restarted while command was running";
        store
            .transition_from_running(
                &session.id,
                SessionStatus::Error,
                Some(error),
                Some(&CompletionReason::RemoteAgentLost),
            )
            .unwrap();
        let handle = RepoSessionHandle {
            session_id: session.id.clone(),
            artifact_kind: RepoArtifactKind::Commit,
            artifact_id: "commit-artifact".to_string(),
        };

        let payload =
            ProjectToolsHandler::repo_session_payload(&store, "repo-session", &handle).unwrap();

        assert_eq!(payload["state"], "failed");
        assert_eq!(payload["completion_reason"], "remote_agent_lost");
        assert_eq!(payload["error_message"], error);
    }

    /// A paused child reports whether Staged will resume it by itself, so a
    /// parent is not told to keep waiting for one that stays paused until
    /// somebody resumes it. The two children pause on the same network
    /// failure; one was in the middle of a tool call.
    #[test]
    fn a_paused_child_reports_whether_staged_will_resume_it() {
        use crate::rate_limit_scheduler::{pause_for_rate_limit, NETWORK_PAUSE_KIND};
        use crate::store::{MessageRole, Session, Store};

        let store = Store::in_memory().unwrap();
        let paused_child = |mid_tool_call: bool| {
            let session = Session::new_running("fix the flake", std::path::Path::new("/tmp"))
                .with_agent("agent-session");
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
            let handle = RepoSessionHandle {
                session_id: session.id.clone(),
                artifact_kind: RepoArtifactKind::Commit,
                artifact_id: "commit-artifact".to_string(),
            };
            ProjectToolsHandler::repo_session_payload(&store, "repo-session", &handle).unwrap()
        };

        let waiting = paused_child(false);
        assert_eq!(waiting["state"], "paused");
        assert_eq!(waiting["completion_reason"], "rate_limited");
        assert_eq!(waiting["will_auto_resume"], true);
        assert!(waiting.get("manual_resume_reason").is_none());

        let manual = paused_child(true);
        assert_eq!(manual["state"], "paused");
        assert_eq!(manual["completion_reason"], "rate_limited");
        assert_eq!(manual["will_auto_resume"], false);
        assert_eq!(
            manual["manual_resume_reason"],
            "tool_call_may_have_been_running"
        );
    }

    /// A child Staged gave up on and one it held back for safety both report
    /// `will_auto_resume` false. The reason tells a parent which it has, so
    /// it does not resume unattended the one the scheduler left for a
    /// person.
    #[test]
    fn a_paused_child_that_will_not_resume_says_why() {
        use crate::rate_limit_scheduler::{pause_for_rate_limit, NETWORK_PAUSE_KIND};
        use crate::store::{Session, Store};

        let store = Store::in_memory().unwrap();
        let payload_of = |session: &Session| {
            let handle = RepoSessionHandle {
                session_id: session.id.clone(),
                artifact_kind: RepoArtifactKind::Commit,
                artifact_id: "commit-artifact".to_string(),
            };
            ProjectToolsHandler::repo_session_payload(&store, "repo-session", &handle).unwrap()
        };
        let pause = |session: &Session, now: i64| {
            assert!(pause_for_rate_limit(
                &store,
                None,
                &session.id,
                Some("Internal error: API Error: Unable to connect to API (ECONNREFUSED)"),
                None,
                Some(NETWORK_PAUSE_KIND),
                now,
            )
            .unwrap());
        };

        // Given up on: the bookkeeping the scheduler stores once a network
        // pause's own probes keep failing.
        let gave_up = Session::new_running("fix the flake", std::path::Path::new("/tmp"))
            .with_agent("agent-session");
        store.create_session(&gave_up).unwrap();
        pause(&gave_up, 10_000);
        store
            .merge_session_provider_metadata(
                &gave_up.id,
                &serde_json::json!({ "staged": { "rateLimitAutoRecovery": {
                    "nextRetryAt": null,
                    "gaveUpAt": 20_000,
                    "reason": "probe_limit_exceeded",
                } } }),
            )
            .unwrap();
        let payload = payload_of(&gave_up);
        assert_eq!(payload["will_auto_resume"], false);
        assert_eq!(payload["manual_resume_reason"], "gave_up_retrying");

        // No agent conversation to resume.
        let no_agent = Session::new_running("fix the flake", std::path::Path::new("/tmp"));
        store.create_session(&no_agent).unwrap();
        pause(&no_agent, 10_000);
        let payload = payload_of(&no_agent);
        assert_eq!(payload["will_auto_resume"], false);
        assert_eq!(payload["manual_resume_reason"], "no_agent_session");

        // Paused with no bookkeeping yet: undecided, so no reason, and the
        // wait keeps going (`wait.rs`).
        let undecided = Session::new_running("fix the flake", std::path::Path::new("/tmp"))
            .with_agent("agent-session");
        store.create_session(&undecided).unwrap();
        assert!(store
            .transition_running_to_rate_limited(&undecided.id, None, None, Some(NETWORK_PAUSE_KIND))
            .unwrap());
        let payload = payload_of(&undecided);
        assert_eq!(payload["state"], "paused");
        assert_eq!(payload["will_auto_resume"], false);
        assert!(payload.get("manual_resume_reason").is_none());
    }

    /// Only a paused child carries the answer: for any other state it would
    /// read as a statement about a session that is running or over.
    #[test]
    fn a_child_that_is_not_paused_says_nothing_about_resuming() {
        use crate::store::{CompletionReason, Session, SessionStatus, Store};

        let store = Store::in_memory().unwrap();
        let session = Session::new_running("fix the flake", std::path::Path::new("/tmp"));
        store.create_session(&session).unwrap();
        let handle = RepoSessionHandle {
            session_id: session.id.clone(),
            artifact_kind: RepoArtifactKind::Commit,
            artifact_id: "commit-artifact".to_string(),
        };
        let payload =
            || ProjectToolsHandler::repo_session_payload(&store, "repo-session", &handle).unwrap();

        assert_eq!(payload()["state"], "running");
        assert!(payload().get("will_auto_resume").is_none());
        assert!(payload().get("manual_resume_reason").is_none());

        store
            .update_session_status(
                &session.id,
                SessionStatus::Completed,
                None,
                Some(&CompletionReason::TurnComplete),
            )
            .unwrap();
        assert_eq!(payload()["state"], "completed");
        assert!(payload().get("will_auto_resume").is_none());
        assert!(payload().get("manual_resume_reason").is_none());
    }

    /// A parent project agent reads a child's note through this payload, so
    /// attached media must arrive as paths it can open, not `staged-media://`
    /// references only the Staged renderer understands.
    #[test]
    fn completed_child_note_hands_media_to_the_parent_as_local_paths() {
        use crate::note_media::refs::extract_media_refs;
        use crate::note_media::tests::{Fixture, PNG};
        use crate::store::{CompletionReason, Note, SessionStatus};

        let f = Fixture::new();
        std::fs::write(f.dir.path().join("shot.png"), PNG).unwrap();
        let ingested = f.ingest("", "![Login form](shot.png)");
        assert!(ingested.markdown.contains("staged-media://"));
        let note =
            Note::new(&f.branch.id, "Login form", &ingested.markdown).with_session(&f.session.id);
        f.store.create_note(&note).unwrap();
        f.store
            .update_session_status(
                &f.session.id,
                SessionStatus::Completed,
                None,
                Some(&CompletionReason::TurnComplete),
            )
            .unwrap();
        let handle = RepoSessionHandle {
            session_id: f.session.id.clone(),
            artifact_kind: RepoArtifactKind::Note,
            artifact_id: note.id.clone(),
        };

        let payload =
            ProjectToolsHandler::repo_session_payload(&f.store, "repo-session", &handle).unwrap();

        assert_eq!(payload["state"], "completed");
        let content = payload["note"]["content"].as_str().unwrap();
        assert!(
            !content.contains("staged-media://"),
            "parent received an unreadable ref: {content}"
        );
        assert!(
            content.starts_with("![Login form]("),
            "caption must survive: {content}"
        );
        let refs = extract_media_refs(content);
        assert_eq!(refs.len(), 1);
        assert_eq!(
            std::fs::read(&refs[0].target).unwrap(),
            PNG,
            "parent must be able to open the path"
        );
    }

    /// The hold-stopped note sweep writes its markers into `error_message`
    /// on a row that stays `completed`/`hold_stopped`. A parent checking the
    /// child must see a completed session, not one that reports an error;
    /// a child that actually failed still hands over its message.
    #[test]
    fn completed_child_status_never_carries_the_sweep_marker() {
        use crate::store::{CompletionReason, Note};

        let store = Store::in_memory().unwrap();
        let project = Project::new("test-owner/test-repo");
        store.create_project(&project).unwrap();
        let branch = Branch::new_remote(&project.id, "notes", "main", "ws-1");
        store.create_branch(&branch).unwrap();
        let session =
            Session::new_running("investigate", Path::new("/tmp")).with_branch(&branch.id);
        store.create_session(&session).unwrap();
        let note = Note::new(&branch.id, "", "").with_session(&session.id);
        store.create_note(&note).unwrap();
        assert!(store
            .transition_from_running(
                &session.id,
                SessionStatus::Completed,
                None,
                Some(&CompletionReason::HoldStopped),
            )
            .unwrap());
        let row = store.get_session(&session.id).unwrap().unwrap();
        let marker = "The wait for this session's background work was stopped before the \
                      agent on ws-1 wrote its note; storing the note it finished on the \
                      workstation.";
        assert!(store
            .mark_hold_stopped_note_recovery_observed(
                &session.id,
                row.updated_at,
                None,
                Some(marker),
            )
            .unwrap()
            .is_some());
        let handle = RepoSessionHandle {
            session_id: session.id.clone(),
            artifact_kind: RepoArtifactKind::Note,
            artifact_id: note.id.clone(),
        };

        let payload =
            ProjectToolsHandler::repo_session_payload(&store, "repo-session", &handle).unwrap();

        assert_eq!(payload["state"], "completed");
        assert_eq!(payload["completion_reason"], "hold_stopped");
        assert!(
            payload.get("error_message").is_none(),
            "a completed child must not report an error: {payload}"
        );

        store
            .update_session_status(
                &session.id,
                SessionStatus::Error,
                Some("agent crashed"),
                None,
            )
            .unwrap();
        let payload =
            ProjectToolsHandler::repo_session_payload(&store, "repo-session", &handle).unwrap();
        assert_eq!(payload["state"], "failed");
        assert_eq!(payload["error_message"], "agent crashed");
    }
}
