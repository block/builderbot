//! Domain types for Staged persistence.

use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::now_timestamp;

use crate::git::Span;

// =============================================================================
// Projects
// =============================================================================

/// Where a project's branches run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectLocation {
    /// Local git worktrees on this machine.
    Local,
    /// Remote Blox workstations.
    Remote,
}

impl ProjectLocation {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

impl FromStr for ProjectLocation {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "local" => Ok(Self::Local),
            "remote" => Ok(Self::Remote),
            other => Err(format!("unknown project location: {other}")),
        }
    }
}

/// A tracked repository (user opt-in).
///
/// Projects are identified by their `id` and may share the same GitHub
/// `owner/repo` slug when they use different subpaths.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    /// User-facing project name.
    pub name: String,
    /// Primary repository identifier, e.g. `"owner/repo"`.
    /// Optional so projects can be created before a repo is attached.
    pub github_repo: Option<String>,
    /// Where this project's branches run by default.
    pub location: ProjectLocation,
    pub subpath: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// The control-server actor that created this project through
    /// `stagedctl`, when one did: `session:<session-id>` for a session
    /// Staged spawned, `app:<grant-id>` for an outside client the user
    /// approved. `None` for projects created from the app's own UI. Set at
    /// creation and never changed. It is attribution only: it decides no
    /// credential's reach (see `web_server/control_scope.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

impl Project {
    /// Backwards-compatible constructor: creates a project named from a repo.
    pub fn new(github_repo: &str) -> Self {
        let fallback_name = github_repo
            .rsplit('/')
            .next()
            .unwrap_or(github_repo)
            .to_string();
        Self::named(&fallback_name).with_primary_repo(github_repo)
    }

    pub fn named(name: &str) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            github_repo: None,
            location: ProjectLocation::Local,
            subpath: None,
            created_at: now,
            updated_at: now,
            created_by: None,
        }
    }

    pub fn with_primary_repo(mut self, github_repo: &str) -> Self {
        self.github_repo = Some(github_repo.to_string());
        self
    }

    /// Record the control-server actor that created this project (see
    /// [`Project::created_by`]). UI creations never call this.
    pub fn with_created_by(mut self, created_by: &str) -> Self {
        self.created_by = Some(created_by.to_string());
        self
    }

    pub fn with_subpath(mut self, subpath: String) -> Self {
        if let Some(repo_name) = self.repo_name().map(str::to_string) {
            if self.name == repo_name {
                self.name = format!("{repo_name} ({subpath})");
            }
        }
        self.subpath = Some(subpath);
        self
    }

    /// Extract the repo name (last component of `owner/repo`) if set.
    pub fn repo_name(&self) -> Option<&str> {
        self.github_repo
            .as_deref()
            .map(|repo| repo.rsplit('/').next().unwrap_or(repo))
    }

    pub fn primary_repo(&self) -> Option<&str> {
        self.github_repo.as_deref()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRepo {
    pub id: String,
    pub project_id: String,
    pub github_repo: String,
    pub subpath: Option<String>,
    pub is_primary: bool,
    pub reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ProjectRepo {
    pub fn new(project_id: &str, github_repo: &str, subpath: Option<String>) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            project_id: project_id.to_string(),
            github_repo: github_repo.to_string(),
            subpath,
            is_primary: false,
            reason: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn primary(mut self) -> Self {
        self.is_primary = true;
        self
    }
}

// =============================================================================
// Branches
// =============================================================================

/// Whether a branch is backed by a local git worktree or a remote Blox workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BranchType {
    /// Local git worktree on this machine.
    Local,
    /// Remote Blox workspace.
    Remote,
}

impl BranchType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

impl FromStr for BranchType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "local" => Ok(Self::Local),
            "remote" => Ok(Self::Remote),
            other => Err(format!("unknown branch type: {other}")),
        }
    }
}

/// Lifecycle status of a remote Blox workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceStatus {
    /// Workspace is being provisioned.
    Starting,
    /// Workspace is running and ready.
    Running,
    /// Workspace has been stopped (can be restarted).
    Stopped,
    /// Workspace has been suspended due to inactivity (can be resumed).
    Suspended,
    /// Workspace encountered an error.
    Error,
}

impl WorkspaceStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Suspended => "suspended",
            Self::Error => "error",
        }
    }
}

impl FromStr for WorkspaceStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "starting" => Ok(Self::Starting),
            "running" => Ok(Self::Running),
            "stopped" => Ok(Self::Stopped),
            "suspended" => Ok(Self::Suspended),
            "error" => Ok(Self::Error),
            other => Err(format!("unknown workspace status: {other}")),
        }
    }
}

/// A logical branch we manage. The branch's working directory (if any) is
/// tracked separately in the `workdirs` table — see `Workdir`.
///
/// Branches can be **local** (backed by a git worktree on this machine) or
/// **remote** (backed by a Blox workspace). Remote branches store additional
/// metadata: the workspace name and its lifecycle status.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Branch {
    pub id: String,
    pub project_id: String,
    /// Repository inside the project this branch belongs to.
    pub project_repo_id: Option<String>,
    pub branch_name: String,
    pub base_branch: String,
    pub pr_number: Option<u64>,
    /// For a branch imported from a fork's pull request, the fork
    /// (`owner/name`) its head lives in. `None` when the head is in the
    /// repository the branch's project repo names (`github_repo`, the one
    /// cloned and used for API calls), which is where a branch created here
    /// is pushed. Per branch, because siblings on one project repo can differ.
    pub head_repo: Option<String>,
    /// Whether this branch is local or remote. Defaults to `Local`.
    pub branch_type: BranchType,
    /// The Blox workspace name (remote branches only).
    pub workspace_name: Option<String>,
    /// Current lifecycle status of the workspace (remote branches only).
    pub workspace_status: Option<WorkspaceStatus>,
    /// PR state: "OPEN", "CLOSED", "MERGED", etc.
    pub pr_state: Option<String>,
    /// Combined checks status: "SUCCESS", "FAILURE", "PENDING", etc.
    pub pr_checks_status: Option<String>,
    /// Review decision: "APPROVED", "CHANGES_REQUESTED", "REVIEW_REQUIRED", etc.
    pub pr_review_decision: Option<String>,
    /// Whether the PR can be merged (not blocked by conflicts, required checks, etc.)
    pub pr_mergeable: Option<bool>,
    /// Whether the PR is a draft
    pub pr_draft: Option<bool>,
    /// GitHub URL to the PR
    pub pr_url: Option<String>,
    /// When the PR was last updated on GitHub (milliseconds since epoch)
    pub pr_updated_at: Option<i64>,
    /// When we last fetched PR status from GitHub (milliseconds since epoch)
    pub pr_fetched_at: Option<i64>,
    /// The SHA of the PR's head commit on GitHub
    pub pr_head_sha: Option<String>,
    /// The PR's title on GitHub, as of the last fetch
    pub pr_title: Option<String>,
    /// Whether the branch has completed its initial setup (worktree created
    /// and prerun actions have had the opportunity to run).
    pub setup_complete: bool,
    /// A push armed to run once the branch and its project are idle
    /// ("Push after current work"). `None` when nothing is armed.
    pub deferred_push: Option<DeferredPush>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A push armed to run once the branch and its project have nothing running,
/// disconnected or queued: "Push after current work" and its force and
/// `--no-verify` variants.
///
/// Persisted on the branch row (`branches.deferred_push`) as one of four
/// names, so the store does not depend on `prs::PushVariant`; `prs` maps
/// between the two. Arming again overwrites the variant; cancelling clears it;
/// a branch delete drops it with the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeferredPush {
    /// Force push (`--force-with-lease`).
    pub force: bool,
    /// Skip git's `pre-push` hook (`--no-verify`).
    pub no_verify: bool,
    /// When it was armed (milliseconds since epoch).
    pub requested_at: i64,
}

impl DeferredPush {
    /// The name the `branches.deferred_push` column stores, and the frontend
    /// reads: `push`, `force`, `push-no-verify` or `force-no-verify`.
    pub fn as_column_name(&self) -> &'static str {
        match (self.force, self.no_verify) {
            (false, false) => "push",
            (true, false) => "force",
            (false, true) => "push-no-verify",
            (true, true) => "force-no-verify",
        }
    }

    /// The inverse of [`Self::as_column_name`]; `None` for an unknown name.
    pub fn parse(name: &str, requested_at: i64) -> Option<Self> {
        let (force, no_verify) = match name {
            "push" => (false, false),
            "force" => (true, false),
            "push-no-verify" => (false, true),
            "force-no-verify" => (true, true),
            _ => return None,
        };
        Some(Self {
            force,
            no_verify,
            requested_at,
        })
    }
}

impl Branch {
    /// Create a new local branch.
    pub fn new(project_id: &str, branch_name: &str, base_branch: &str) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            project_id: project_id.to_string(),
            project_repo_id: None,
            branch_name: branch_name.to_string(),
            base_branch: base_branch.to_string(),
            pr_number: None,
            head_repo: None,
            branch_type: BranchType::Local,
            workspace_name: None,
            workspace_status: None,
            pr_state: None,
            pr_checks_status: None,
            pr_review_decision: None,
            pr_mergeable: None,
            pr_draft: None,
            pr_url: None,
            pr_updated_at: None,
            pr_fetched_at: None,
            pr_head_sha: None,
            pr_title: None,
            setup_complete: false,
            deferred_push: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Create a new remote branch backed by a Blox workspace.
    pub fn new_remote(
        project_id: &str,
        branch_name: &str,
        base_branch: &str,
        workspace_name: &str,
    ) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            project_id: project_id.to_string(),
            project_repo_id: None,
            branch_name: branch_name.to_string(),
            base_branch: base_branch.to_string(),
            pr_number: None,
            head_repo: None,
            branch_type: BranchType::Remote,
            workspace_name: Some(workspace_name.to_string()),
            workspace_status: Some(WorkspaceStatus::Starting),
            pr_state: None,
            pr_checks_status: None,
            pr_review_decision: None,
            pr_mergeable: None,
            pr_draft: None,
            pr_url: None,
            pr_updated_at: None,
            pr_fetched_at: None,
            pr_head_sha: None,
            pr_title: None,
            setup_complete: false,
            deferred_push: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn with_pr(mut self, pr_number: u64) -> Self {
        self.pr_number = Some(pr_number);
        self
    }

    /// Record the fork the branch's pull request is headed in; see
    /// [`Branch::head_repo`].
    pub fn with_head_repo(mut self, head_repo: Option<String>) -> Self {
        self.head_repo = head_repo;
        self
    }

    pub fn with_project_repo(mut self, project_repo_id: &str) -> Self {
        self.project_repo_id = Some(project_repo_id.to_string());
        self
    }
}

// =============================================================================
// Workdirs
// =============================================================================

/// A filesystem location where git operations can happen.
///
/// A workdir is a pooled resource owned by a project. It may be a
/// `git worktree` or the main repository checkout itself. A branch is
/// assigned to a workdir when it needs one (agent work, user browsing)
/// and released when it doesn't.
///
/// - `branch_id = Some(...)` → the workdir is **occupied** by that branch.
/// - `branch_id = None` → the workdir is **available** for assignment.
///
/// In "full" mode (current default), each branch gets its own dedicated
/// workdir created via `git worktree add`. In future "shared" or "pool"
/// modes, multiple branches will share a smaller set of workdirs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Workdir {
    pub id: String,
    pub project_id: String,
    pub path: String,
    pub branch_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Workdir {
    pub fn new(project_id: &str, path: &str) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            project_id: project_id.to_string(),
            path: path.to_string(),
            branch_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn with_branch(mut self, branch_id: &str) -> Self {
        self.branch_id = Some(branch_id.to_string());
        self
    }
}

// =============================================================================
// Sessions
// =============================================================================

/// Session status — the single source of truth for session lifecycle.
///
/// Used both for persisted state in SQLite and for in-memory tracking by
/// the SessionManager. `Running` means the agent connection is alive
/// (whether idle or actively streaming). The SessionManager tracks
/// `is_processing` separately as a transient in-memory flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Queued,
    Running,
    /// A Blox session whose remote turn may still be running on the
    /// workstation, but which no Staged process is connected to — the proxy
    /// transport was lost mid-turn, or Staged quit and detached it.
    ///
    /// Not terminal: no completion hooks or side effects have run, and the
    /// branch queue treats it as busy, the same as `Running`. Unlike
    /// `Running` it has no owner (`owner_pid` is NULL), so no process's
    /// orphan recovery will claim it.
    ///
    /// Downgrades never see one: the status arrived with migrations 0037 and
    /// 0038, and a build from before them refuses to open a database whose
    /// schema is newer than it knows. A build that did read one anyway
    /// parses unknown statuses as `Error`, ending the row rather than
    /// failing the load.
    Disconnected,
    Paused,
    Completed,
    Error,
    Cancelled,
}

impl SessionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Disconnected => "disconnected",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "disconnected" => Some(Self::Disconnected),
            "paused" => Some(Self::Paused),
            "completed" => Some(Self::Completed),
            "error" | "failed" => Some(Self::Error),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Why a session reached its terminal state.
///
/// Stored alongside `SessionStatus` to distinguish between different kinds
/// of completion, cancellation, and failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionReason {
    /// Agent finished its turn normally (`prompt()` → `Ok`).
    TurnComplete,
    /// The turn finished, but the session was held open for background work
    /// and the hold's hard cap expired before that work could be confirmed
    /// drained — so the wait was truncated. Post-completion hooks still ran
    /// best-effort; the session is resumable so the user can nudge it.
    HeldUntilCap,
    /// The turn finished, but the wait for its background work was stopped
    /// before quiescence — the user pressed Stop mid-hold, or the agent
    /// process exited under it. Same truncated-wait semantics as
    /// [`Self::HeldUntilCap`]: hooks ran best-effort, resumable.
    HoldStopped,
    /// Direct user stop, legacy unknown stop, or generic cancellation.
    Interrupted,
    /// A parent project session stopped this repo session.
    ProjectSessionInterrupted,
    /// Agent process exited or connection was lost.
    Crashed,
    /// The session's remote (Blox) agent process was lost under it: its
    /// output ended, or bloxlet reports it stopped — e.g. bloxlet restarted
    /// under it. The error message names the cause.
    RemoteAgentLost,
    /// Paused for an automatic resume. The provider reported a rate or usage
    /// limit, or the prompt failed on the network: `rate_limit_kind` is
    /// `"network"` for the latter. The name predates the network case.
    RateLimited,
    /// Staged closed while the session was still running.
    AppQuit,
    /// Staged lost a session that was running on a remote workspace, and the
    /// workstation held no completed deliverable for it when Staged next
    /// looked. The agent may still be working there; the session is
    /// resumable. (A remote session whose note *was* found on the
    /// workstation completes with [`Self::TurnComplete`] instead.)
    Detached,
    /// Legacy sessions or indeterminate cause.
    Unknown,
}

impl CompletionReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TurnComplete => "turn_complete",
            Self::HeldUntilCap => "held_until_cap",
            Self::HoldStopped => "hold_stopped",
            Self::Interrupted => "interrupted",
            Self::ProjectSessionInterrupted => "project_session_interrupted",
            Self::Crashed => "crashed",
            Self::RemoteAgentLost => "remote_agent_lost",
            Self::RateLimited => "rate_limited",
            Self::AppQuit => "app_quit",
            Self::Detached => "detached",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "turn_complete" => Some(Self::TurnComplete),
            "held_until_cap" => Some(Self::HeldUntilCap),
            "hold_stopped" => Some(Self::HoldStopped),
            "interrupted" => Some(Self::Interrupted),
            "project_session_interrupted" => Some(Self::ProjectSessionInterrupted),
            "crashed" => Some(Self::Crashed),
            "remote_agent_lost" => Some(Self::RemoteAgentLost),
            "rate_limited" => Some(Self::RateLimited),
            "app_quit" => Some(Self::AppQuit),
            "detached" => Some(Self::Detached),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// Whether a session that ended for this reason is worth resuming — its
    /// work was cut short rather than finished.
    ///
    /// Mirrored by `RESUMABLE_REASONS` in `src/lib/types.ts`, which is what
    /// actually offers the user the Resume affordance; keep the two in step.
    /// `TurnComplete` is *not* resumable: the agent said it was done.
    pub fn is_resumable(&self) -> bool {
        match self {
            Self::HeldUntilCap
            | Self::HoldStopped
            | Self::Interrupted
            | Self::ProjectSessionInterrupted
            | Self::Crashed
            | Self::RemoteAgentLost
            | Self::RateLimited
            | Self::AppQuit
            | Self::Detached => true,
            Self::TurnComplete | Self::Unknown => false,
        }
    }
}

/// Where an independent commit session is in its life.
///
/// An independent commit session implements its change in a private side
/// worktree, in parallel with the branch's other work, then joins the
/// branch's serial queue and applies its commits to the branch's own worktree
/// when its turn comes. A session with no phase is an ordinary serial one.
///
/// The phase is stored beside [`SessionStatus`], not folded into it, because
/// each status means something different in each phase:
///
/// | Phase | `queued` | `running` |
/// |---|---|---|
/// | `Implementing` | waiting for a parallel slot | working in the side worktree |
/// | `AwaitingIntegration` | waiting for the branch's exclusive slot | (not a resting state) |
/// | `Integrating` | (not a resting state) | applying its commits to the branch's worktree |
///
/// A session that stops or fails keeps the phase it was in, so the phase
/// also says which part did not finish. The transitions are the
/// compare-and-set writes in `store/independent_sessions.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndependentPhase {
    /// Waiting to start, or working in the side worktree. Does not hold the
    /// branch's exclusive slot.
    Implementing,
    /// Implementation ended with commits; the session is waiting for its turn
    /// on the branch's queue.
    AwaitingIntegration,
    /// The session holds the branch's exclusive slot and is applying its
    /// commits to the branch's worktree.
    Integrating,
    /// The session's commits are on the branch.
    Integrated,
}

impl IndependentPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Implementing => "implementing",
            Self::AwaitingIntegration => "awaiting_integration",
            Self::Integrating => "integrating",
            Self::Integrated => "integrated",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "implementing" => Some(Self::Implementing),
            "awaiting_integration" => Some(Self::AwaitingIntegration),
            "integrating" => Some(Self::Integrating),
            "integrated" => Some(Self::Integrated),
            _ => None,
        }
    }
}

/// A unit of AI work. Sessions are standalone records; artifacts (commits,
/// notes, reviews) point at them via `session_id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub prompt: String,
    pub status: SessionStatus,
    pub working_dir: String,
    /// Which agent provider ran this session (e.g. "goose", "claude").
    /// Protocol-agnostic — survives a switch from ACP to another protocol.
    pub provider: Option<String>,
    /// Protocol-level session ID used by the agent for conversation
    /// resumption (e.g. the ACP session ID returned by `new_session`).
    pub agent_id: Option<String>,
    pub error_message: Option<String>,
    /// Why the session reached its terminal state. `None` while running/queued.
    pub completion_reason: Option<CompletionReason>,
    /// Protocol/provider metadata captured during the run, such as structured
    /// ACP prompt errors, prompt stop reasons, and usage update metadata.
    pub provider_metadata: Option<serde_json::Value>,
    /// Provider-reported reset time for a rate/usage limit, when available.
    pub rate_limit_resets_at: Option<String>,
    /// Provider-specific limit kind, when available.
    pub rate_limit_kind: Option<String>,
    /// Whether Staged will resume this session by itself: it is paused on a
    /// provider limit or a network failure, and its retry bookkeeping says a
    /// resume is coming (`rate_limit_scheduler::will_auto_resume`). False for
    /// a paused session left for a manual resume, and for every session that
    /// is not paused.
    ///
    /// Not a column. Populated at query time from the row's own `status`,
    /// `completion_reason` and `provider_metadata`, so that the app and the
    /// project tool read the scheduler's answer and do not each work it out
    /// from the bookkeeping.
    #[serde(skip_deserializing)]
    pub will_auto_resume: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// PID of the Staged process that owns this session while it is running.
    /// Used on startup to detect sessions orphaned by a dead process.
    pub owner_pid: Option<u32>,
    /// Pipeline execution state. When present, the session was started via a
    /// command pipeline (deterministic steps before/instead of AI).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<PipelineExecution>,
    /// Selected ACP config values to apply before prompting the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_config_selection: Option<AcpConfigSelection>,
    /// Latest session title pushed by the agent via ACP `session_info_update`.
    /// Used as an interim display name while the session is running. A title
    /// that only repeats a message Staged sent is never stored, and one an
    /// earlier build stored is cleared when the agent sends it again (see
    /// `session_titles::title_echoes_input`).
    #[serde(default)]
    pub acp_title: Option<String>,
    /// Branch this session belongs to — the branch queue's scheduling key.
    ///
    /// Set for every branch-scoped session (commit, note, review, and the
    /// pr/push/pull pipelines), so "what is queued or running on this branch"
    /// is a single-table read and completion side-effects can resolve the
    /// branch after the session's artifact is gone. The artifact rows keep
    /// their own `session_id` for the timeline; they are not consulted for
    /// scheduling. `None` for project-level and Pikchr child sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
    /// When this session's pipeline (pr/push) completion outcome events were
    /// delivered. A one-shot marker: it means "outcome events for this session
    /// were delivered once", *not* "the session finished once". Resuming a
    /// finished pr/push session completes it again, and the stale pipeline plus
    /// transcript would otherwise re-fire those effects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_effects_at: Option<i64>,
    /// Session that spawned this one: the project session behind a
    /// `start_repo_session` call, or the note session behind a Pikchr diagram
    /// sub-session. `None` for sessions a user started directly.
    ///
    /// Unlike `Note::parent_project_note_id`, which only traces `child_note`
    /// outcomes, this covers every spawned session — which is what lets the
    /// project detail view show a running project session's in-flight children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// HEAD of the session's worktree when its run started — the base the
    /// branch's new commits are found against. Persisted so a session that
    /// outlives its runner (a `Disconnected` Blox session) can still find
    /// the commits its remote turn made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_head_sha: Option<String>,
    /// Blox `ws` command id of the remote agent process serving this
    /// session, when known: pinned by the reconcile service the first time
    /// it finds a `Disconnected` session's process, so later reads and
    /// attaches reach that process rather than a replacement Blox started in
    /// its place. Cleared when a new turn starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blox_command_id: Option<String>,
    /// The control-server actor that started this session through
    /// `stagedctl`, when one did: `session:<session-id>` for a session
    /// Staged spawned, `app:<grant-id>` for an outside client the user
    /// approved. `None` for starts made from the app's own UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<String>,
    /// Where an independent commit session is in its life. `None` for an
    /// ordinary serial session, which is every session of any other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent_phase: Option<IndependentPhase>,
    /// The commit an independent session's side worktree was created at: the
    /// start of the range of commits it applies to the branch. `None` until
    /// that worktree exists, and for serial sessions.
    ///
    /// Kept apart from [`Self::pre_head_sha`], which is rewritten each time
    /// the session is resumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent_base_sha: Option<String>,
}

/// Persistent follow-up message waiting to be sent to an existing session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedSessionMessage {
    pub id: String,
    pub session_id: String,
    pub branch_id: Option<String>,
    pub content: String,
    pub image_ids: Vec<String>,
    pub status: QueuedSessionMessageStatus,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub claimed_at: Option<i64>,
    pub owner_pid: Option<u32>,
    pub sent_message_id: Option<i64>,
}

impl QueuedSessionMessage {
    pub fn new(
        session_id: &str,
        branch_id: Option<&str>,
        content: &str,
        image_ids: &[String],
    ) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            branch_id: branch_id.map(str::to_string),
            content: content.to_string(),
            image_ids: image_ids.to_vec(),
            status: QueuedSessionMessageStatus::Queued,
            last_error: None,
            created_at: now,
            updated_at: now,
            claimed_at: None,
            owner_pid: None,
            sent_message_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuedSessionMessageStatus {
    Queued,
    Sending,
    Sent,
}

impl QueuedSessionMessageStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Sent => "sent",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(Self::Queued),
            "sending" => Some(Self::Sending),
            "sent" => Some(Self::Sent),
            _ => None,
        }
    }
}

impl Session {
    pub fn new_running(prompt: &str, working_dir: &Path) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            prompt: prompt.to_string(),
            status: SessionStatus::Running,
            working_dir: working_dir.to_string_lossy().to_string(),
            provider: None,
            agent_id: None,
            error_message: None,
            completion_reason: None,
            provider_metadata: None,
            rate_limit_resets_at: None,
            rate_limit_kind: None,
            will_auto_resume: false,
            created_at: now,
            updated_at: now,
            owner_pid: Some(std::process::id()),
            pipeline: None,
            acp_config_selection: None,
            acp_title: None,
            branch_id: None,
            completion_effects_at: None,
            parent_session_id: None,
            pre_head_sha: None,
            blox_command_id: None,
            started_by: None,
            independent_phase: None,
            independent_base_sha: None,
        }
    }

    /// Create a queued session. The prompt is stored but no agent is spawned.
    /// The working_dir is left empty since it will be resolved when the session
    /// is actually started (drained).
    pub fn new_queued(prompt: &str) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            prompt: prompt.to_string(),
            status: SessionStatus::Queued,
            working_dir: String::new(),
            provider: None,
            agent_id: None,
            error_message: None,
            completion_reason: None,
            provider_metadata: None,
            rate_limit_resets_at: None,
            rate_limit_kind: None,
            will_auto_resume: false,
            created_at: now,
            updated_at: now,
            owner_pid: None,
            pipeline: None,
            acp_config_selection: None,
            acp_title: None,
            branch_id: None,
            completion_effects_at: None,
            parent_session_id: None,
            pre_head_sha: None,
            blox_command_id: None,
            started_by: None,
            independent_phase: None,
            independent_base_sha: None,
        }
    }

    pub fn with_provider(mut self, provider: &str) -> Self {
        self.provider = Some(provider.to_string());
        self
    }

    /// Link a session to its branch so the branch queue sees it. Every
    /// branch-scoped insert must call this; see [`Session::branch_id`].
    pub fn with_branch(mut self, branch_id: &str) -> Self {
        self.branch_id = Some(branch_id.to_string());
        self
    }

    /// Record the session that spawned this one (a project session starting a
    /// repo session, or a note session starting a Pikchr sub-session).
    pub fn with_parent_session(mut self, parent_session_id: &str) -> Self {
        self.parent_session_id = Some(parent_session_id.to_string());
        self
    }

    pub fn with_agent(mut self, agent_id: &str) -> Self {
        self.agent_id = Some(agent_id.to_string());
        self
    }

    /// Record the control-server actor that started this session (see
    /// [`Session::started_by`]). UI starts never call this.
    pub fn with_started_by(mut self, started_by: &str) -> Self {
        self.started_by = Some(started_by.to_string());
        self
    }

    /// Make this an independent commit session, starting in
    /// [`IndependentPhase::Implementing`] (see [`Session::independent_phase`]).
    /// The base commit is recorded once the side worktree exists.
    pub fn as_independent(mut self) -> Self {
        self.independent_phase = Some(IndependentPhase::Implementing);
        self
    }

    pub fn with_acp_config_selection(mut self, selection: AcpConfigSelection) -> Self {
        self.acp_config_selection = Some(selection);
        self
    }
}

/// Session-level ACP config selections keyed by product-facing category.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpConfigSelection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<AcpConfigValueSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<AcpConfigValueSelection>,
}

/// Selected value for one ACP `session/set_config_option` config ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpConfigValueSelection {
    pub config_id: String,
    pub value_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

// =============================================================================
// Commits
// =============================================================================

/// Our metadata about a commit on a branch.
///
/// Git is authoritative for all commit data (message, diff, tree, etc.).
/// This record exists to link commits to the AI session that produced them
/// and to represent pending commits (where `sha` is `None` until the
/// commit lands in git).
///
/// If a commit disappears from git (rebase, reset), this row is harmlessly
/// orphaned — the frontend should cross-reference with actual git history.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Commit {
    pub id: String,
    pub branch_id: String,
    pub sha: Option<String>,
    pub session_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Commit {
    /// Create a pending commit (session in progress, SHA not yet known).
    pub fn new_pending(branch_id: &str) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            branch_id: branch_id.to_string(),
            sha: None,
            session_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Create a completed commit with a known SHA.
    pub fn new_with_sha(branch_id: &str, sha: &str) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            branch_id: branch_id.to_string(),
            sha: Some(sha.to_string()),
            session_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn with_session(mut self, session_id: &str) -> Self {
        self.session_id = Some(session_id.to_string());
        self
    }
}

// =============================================================================
// Session Messages
// =============================================================================

/// Role for session messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
    ToolCall,
    ToolResult,
}

impl MessageRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool_call" => Some(Self::ToolCall),
            "tool_result" => Some(Self::ToolResult),
            _ => None,
        }
    }
}

/// A message in a session transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMessage {
    pub id: i64,
    pub session_id: String,
    pub role: MessageRole,
    pub content: String,
    pub created_at: i64,
    /// Image IDs attached to this message (user messages only).
    /// Stored as a JSON array string in the DB, deserialized to a Vec here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_ids: Vec<String>,
    #[serde(flatten)]
    pub acp: AcpMessageMetadata,
}

/// ACP metadata attached to a transcript row.
///
/// These fields preserve richer ACP v1 events without changing the legacy
/// transcript projection consumed by the current UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AcpMessageMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_event_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_protocol_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_agent_capabilities: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_auth_methods: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_agent_info: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_tool_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_tool_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_raw_input: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_raw_output: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_content: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_locations: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_usage: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_info: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_config_options: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_mode_state: Option<serde_json::Value>,
    /// Attribution for rows the agent produced outside a live user turn — a
    /// background continuation while the session was held open. `None` is the
    /// ordinary case: part of a turn the user prompted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_origin: Option<String>,
}

// =============================================================================
// Notes
// =============================================================================

/// An AI-generated markdown document tied to a branch.
///
/// Notes may be created empty (with a `session_id`) while the AI is still
/// generating content. The frontend can check the linked session's status
/// to determine if the note is still in progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    pub id: String,
    pub branch_id: String,
    pub session_id: Option<String>,
    pub title: String,
    pub content: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// When this note's content became readable: for a session note, when the
    /// session finished producing it, so `None` while that session still runs.
    /// A note with no session is set at save time, body or not — see
    /// [`Note::new_standalone`].
    pub completed_at: Option<i64>,
    /// AI-suggested prompt for a follow-up commit session.
    pub suggested_next_commit_step: Option<String>,
    /// AI-suggested prompt for a follow-up note session.
    pub suggested_next_note_step: Option<String>,
    /// When set, this note is a child aggregated under the given project note
    /// rather than a standalone branch note. Children are hidden from the
    /// branch timeline and fetched via the parent project-note view.
    pub parent_project_note_id: Option<String>,
    /// How the note's content came to be. `None` means a session produced it;
    /// [`Note::SUBTYPE_WRITTEN`] means the user authored it directly and it can
    /// be edited in place.
    pub subtype: Option<String>,
    /// When the user last opened the note. Once `completed_at` is set the note
    /// reads as unread while this is unset or older than it; see
    /// `Store::set_note_read`. An agent revision clears it, so the user sees
    /// the new content as unread.
    pub read_at: Option<i64>,
}

impl Note {
    /// Subtype marking a note the user wrote themselves rather than one an
    /// agent session produced. Only these are editable via `update_note`.
    pub const SUBTYPE_WRITTEN: &'static str = "written";

    pub fn new(branch_id: &str, title: &str, content: &str) -> Self {
        let now = now_timestamp();
        let has_content = !content.is_empty();
        Self {
            id: Uuid::new_v4().to_string(),
            branch_id: branch_id.to_string(),
            session_id: None,
            title: title.to_string(),
            content: content.to_string(),
            created_at: now,
            updated_at: now,
            completed_at: if has_content { Some(now) } else { None },
            suggested_next_commit_step: None,
            suggested_next_note_step: None,
            parent_project_note_id: None,
            subtype: None,
            read_at: None,
        }
    }

    /// Build a note that has no owning session, and is therefore complete the
    /// moment it is saved — even with an empty body.
    ///
    /// The editor has no title field, so a one-line note stores its whole text
    /// as the title and leaves `content` empty. Under [`Note::new`] that is
    /// indistinguishable from a session stub still generating, and consumers
    /// that skip pending notes (branch history, the `#note:` picker) drop it.
    /// Nothing will ever fill a session-less note in, so it is never pending.
    pub fn new_standalone(branch_id: &str, title: &str, content: &str) -> Self {
        let mut note = Self::new(branch_id, title, content);
        note.completed_at = Some(note.updated_at);
        note
    }

    pub fn with_session(mut self, session_id: &str) -> Self {
        self.session_id = Some(session_id.to_string());
        self
    }

    pub fn with_parent_project_note(mut self, id: &str) -> Self {
        self.parent_project_note_id = Some(id.to_string());
        self
    }

    pub fn with_subtype(mut self, subtype: &str) -> Self {
        self.subtype = Some(subtype.to_string());
        self
    }

    pub fn is_written(&self) -> bool {
        self.subtype.as_deref() == Some(Self::SUBTYPE_WRITTEN)
    }

    /// Whether the note reads as read; see [`reads_as_read`].
    pub fn is_read(&self) -> bool {
        reads_as_read(self.completed_at, self.read_at)
    }

    /// Start a just-built note read or unread; see [`initial_read_at`].
    pub fn set_initial_read(&mut self, read: bool) {
        self.read_at = initial_read_at(self.completed_at, read);
    }
}

/// Whether a note or project note reads as read: its content has landed and
/// the user opened it since. Mirrors the frontend's `isNoteUnread`.
fn reads_as_read(completed_at: Option<i64>, read_at: Option<i64>) -> bool {
    matches!((completed_at, read_at), (Some(completed), Some(read)) if read >= completed)
}

/// The `read_at` a just-built note starts with: read as of when it landed, or
/// unread. A note the user wrote starts read, and a copy takes its source's
/// state; everything else is new to the user.
fn initial_read_at(completed_at: Option<i64>, read: bool) -> Option<i64> {
    if read {
        completed_at
    } else {
        None
    }
}

// =============================================================================
// Project Notes
// =============================================================================

/// A note scoped to a project (not a specific branch).
///
/// Project notes capture cross-cutting context, research, or decisions
/// that apply to the project as a whole. They are injected into every
/// branch session's context so the agent has project-level awareness.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectNote {
    pub id: String,
    pub project_id: String,
    pub session_id: Option<String>,
    pub title: String,
    pub content: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// When the AI session finished producing this project note's content.
    /// `None` while the session is still running.
    pub completed_at: Option<i64>,
    /// AI-suggested prompt for a follow-up commit session.
    pub suggested_next_commit_step: Option<String>,
    /// AI-suggested prompt for a follow-up note session.
    pub suggested_next_note_step: Option<String>,
    /// When the user last opened the note; see [`Note::read_at`].
    pub read_at: Option<i64>,
    /// Resolved session status (e.g. "running", "completed", "cancelled").
    /// Populated at query time via `resolve_session_status()`.
    #[serde(skip_deserializing)]
    pub session_status: Option<String>,
    /// Why the session reached its terminal state.
    #[serde(skip_deserializing)]
    pub completion_reason: Option<String>,
    /// When the session's chat last got a reply it shows. Populated at query
    /// time, like `session_status`.
    #[serde(skip_deserializing)]
    pub last_chat_message_at: Option<i64>,
    /// When the user last read the session's chat (`sessions.chat_read_at`).
    #[serde(skip_deserializing)]
    pub chat_read_at: Option<i64>,
    /// Provider-reported reset time for a rate/usage limit, when available.
    #[serde(skip_deserializing)]
    pub rate_limit_resets_at: Option<String>,
    /// Provider-specific limit kind, when available.
    #[serde(skip_deserializing)]
    pub rate_limit_kind: Option<String>,
    /// The session's [`Session::will_auto_resume`]: the row's Resume button
    /// reads "Resume now" only when a resume is coming anyway.
    #[serde(skip_deserializing)]
    pub will_auto_resume: bool,
}

impl ProjectNote {
    pub fn new(project_id: &str, title: &str, content: &str) -> Self {
        let now = now_timestamp();
        let has_content = !content.is_empty();
        Self {
            id: Uuid::new_v4().to_string(),
            project_id: project_id.to_string(),
            session_id: None,
            title: title.to_string(),
            content: content.to_string(),
            created_at: now,
            updated_at: now,
            completed_at: if has_content { Some(now) } else { None },
            suggested_next_commit_step: None,
            suggested_next_note_step: None,
            read_at: None,
            session_status: None,
            completion_reason: None,
            last_chat_message_at: None,
            chat_read_at: None,
            rate_limit_resets_at: None,
            rate_limit_kind: None,
            will_auto_resume: false,
        }
    }

    pub fn with_session(mut self, session_id: &str) -> Self {
        self.session_id = Some(session_id.to_string());
        self
    }

    /// Whether the note reads as read; see [`Note::is_read`].
    pub fn is_read(&self) -> bool {
        reads_as_read(self.completed_at, self.read_at)
    }

    /// Start a just-built note read or unread; see [`Note::set_initial_read`].
    pub fn set_initial_read(&mut self, read: bool) {
        self.read_at = initial_read_at(self.completed_at, read);
    }
}

// =============================================================================
// Note versions
// =============================================================================

/// The title and body a note or project note held before a write replaced
/// them (`note_versions`). The note's current text is never stored as one, so
/// a note that has not been revised has none; see `store/note_versions.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteVersion {
    pub id: String,
    /// The `notes.id` or `project_notes.id` this was a version of.
    pub note_id: String,
    pub title: String,
    pub content: String,
    /// When this text was written: the note's `updated_at` at the moment it
    /// was replaced. Nudged forward where needed so that a note's versions
    /// order by it, oldest first.
    pub saved_at: i64,
}

// =============================================================================
// Images
// =============================================================================

/// An image attached to a branch.
///
/// The image file is stored on disk at
/// `<project_worktree_root>/images/<id>.<ext>`. The `project_id` field
/// determines the filesystem location; the `filename` field preserves the
/// original upload name (and its extension).
/// Session-scoped note attachments also use this record for `video/*` media.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Image {
    pub id: String,
    pub branch_id: Option<String>,
    pub project_id: String,
    pub session_id: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub created_at: i64,
    /// Pixel size and density read from the file's own metadata; None for
    /// videos, PDFs, rows that predate the columns and have not been read
    /// back yet, and files whose headers could not be parsed (those hold a
    /// zero sentinel from the attach or the first read, so they are not
    /// read again).
    #[serde(default)]
    pub dimensions: Option<ImageDimensions>,
}

/// Intrinsic size of a raster image and the pixel density its metadata
/// declares, so a 1320x960 Retina capture can be laid out at 660x480.
///
/// `density` is 2, 3, or 4 when the PNG `pHYs` chunk or a JPEG's JFIF/EXIF
/// resolution says 144, 216, or 288 dpi — the multiples of 72 screenshot
/// tools write — and 1 otherwise, including the 300 or 600 dpi print intent
/// of cameras and scanners (see `note_media::dimensions`). The size is as
/// drawn, so a JPEG with a quarter-turn EXIF orientation has its stored axes
/// swapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
    pub density: u8,
}

/// Sentinel value stored in `images.session_id` for images that are being
/// composed in a modal but haven't been submitted yet.  The branch-timeline
/// query (`WHERE session_id IS NULL`) naturally excludes these, so they never
/// appear in the timeline.  When a session is actually started the runner
/// overwrites this with the real session ID via `set_images_session_id`.
/// On app startup any images still marked pending are cleaned up.
pub const PENDING_SESSION_ID: &str = "pending";

/// Sentinel stored in `images.session_id` for media that belongs to a note
/// with no session of its own (a note copied into another project). Like a
/// real session id it keeps the row out of the branch-timeline query and lets
/// `note_media::cleanup_unreferenced` remove the file once the note no longer
/// references it; unlike one it pins no `sessions` row, so the GC triggers
/// stay free to collect the session the media was copied from.
pub const NOTE_MEDIA_SESSION_ID: &str = "note";

impl Image {
    /// Create a new image record.
    ///
    /// When `pending` is true the image is created with
    /// `session_id = "pending"` so it is invisible in the branch timeline
    /// until a session is started (at which point the runner overwrites it
    /// with the real session ID).  Pass `false` for images that should
    /// appear in the timeline immediately (e.g. direct branch-card drops).
    pub fn new(
        branch_id: Option<&str>,
        project_id: &str,
        filename: &str,
        mime_type: &str,
        size_bytes: i64,
        pending: bool,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            branch_id: branch_id.map(|s| s.to_string()),
            project_id: project_id.to_string(),
            session_id: if pending {
                Some(PENDING_SESSION_ID.to_string())
            } else {
                None
            },
            filename: filename.to_string(),
            mime_type: mime_type.to_string(),
            size_bytes,
            created_at: now_timestamp(),
            dimensions: None,
        }
    }

    pub fn with_session(mut self, session_id: &str) -> Self {
        self.session_id = Some(session_id.to_string());
        self
    }
}

// =============================================================================
// Recent Repos
// =============================================================================

/// A recently used repository to simplify project creation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentRepo {
    pub id: String,
    pub github_repo: String,
    pub subpath: Option<String>,
    pub last_used_at: i64,
}

impl RecentRepo {
    pub fn new(github_repo: &str, subpath: Option<String>) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            github_repo: github_repo.to_string(),
            subpath,
            last_used_at: now,
        }
    }
}

// =============================================================================
// Project Actions
// =============================================================================

/// Re-export ActionType and RunDetectionMode from builderbot-actions crate as the single source of truth.
pub use builderbot_actions::ActionType;
pub use builderbot_actions::RunDetectionMode;

/// Durable action context keyed by GitHub repo + optional subpath.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionContext {
    pub id: String,
    pub github_repo: String,
    pub subpath: Option<String>,
    pub has_detected_actions: bool,
    pub detecting_actions: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ActionContext {
    pub fn new(github_repo: impl Into<String>, subpath: Option<String>) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            github_repo: github_repo.into(),
            subpath,
            has_detected_actions: false,
            detecting_actions: false,
            created_at: now,
            updated_at: now,
        }
    }
}

/// A configurable action (build, test, format, etc.) scoped to a repo context.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoAction {
    pub id: String,
    pub context_id: String,
    pub name: String,
    pub command: String,
    pub action_type: ActionType,
    pub sort_order: i32,
    pub run_detection_mode: Option<RunDetectionMode>,
    /// Whether the action gets its own button in a card header.
    pub pinned: bool,
    /// Kebab-case Lucide icon name for that button, or `None` for the default
    /// icon of the action's type.
    pub icon: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RepoAction {
    pub fn new(
        context_id: String,
        name: String,
        command: String,
        action_type: ActionType,
        sort_order: i32,
    ) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            context_id,
            name,
            command,
            action_type,
            sort_order,
            run_detection_mode: None,
            pinned: false,
            icon: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn with_pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }

    pub fn with_icon(mut self, icon: Option<String>) -> Self {
        self.icon = icon;
        self
    }
}

/// One context's actions, as grouped by the bulk `list_all_repo_actions` query.
/// Callers key contexts by repo + subpath rather than context id, so the
/// context's identity travels alongside its actions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoContextActions {
    pub github_repo: String,
    pub subpath: Option<String>,
    pub actions: Vec<RepoAction>,
}

// =============================================================================
// Reviews
// =============================================================================

/// What scope of changes a review covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewScope {
    /// Review of a single commit's diff (parent..commit).
    Commit,
    /// Review of the full branch diff (base..commit) as of a point in time.
    Branch,
}

impl ReviewScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Branch => "branch",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "commit" => Some(Self::Commit),
            "branch" => Some(Self::Branch),
            _ => None,
        }
    }
}

/// A review anchored to a specific commit on a branch.
///
/// The diff range is derived, not stored:
/// - **Commit scope**: `commit_sha~1..commit_sha`
/// - **Branch scope**: `base_branch..commit_sha` (branch knows its base)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub id: String,
    pub branch_id: String,
    pub commit_sha: String,
    pub scope: ReviewScope,
    pub session_id: Option<String>,
    /// AI-generated one-sentence title summarising the review's confidence.
    pub title: Option<String>,
    /// Paths that have been marked as reviewed.
    pub reviewed: Vec<String>,
    /// Comments attached to specific locations.
    pub comments: Vec<Comment>,
    /// Paths of reference files (files outside the diff that were viewed).
    pub reference_files: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// When the AI session finished producing this review.
    /// `None` while the session is still running.
    pub completed_at: Option<i64>,
}

impl Review {
    pub fn new(branch_id: &str, commit_sha: &str, scope: ReviewScope) -> Self {
        let now = now_timestamp();
        Self {
            id: Uuid::new_v4().to_string(),
            branch_id: branch_id.to_string(),
            commit_sha: commit_sha.to_string(),
            scope,
            session_id: None,
            title: None,
            reviewed: Vec::new(),
            comments: Vec::new(),
            reference_files: Vec::new(),
            created_at: now,
            updated_at: now,
            completed_at: None,
        }
    }

    pub fn with_session(mut self, session_id: &str) -> Self {
        self.session_id = Some(session_id.to_string());
        self
    }
}

/// Who authored a comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentAuthor {
    /// Comment written by the user.
    User,
    /// Comment generated by an AI agent.
    Agent,
}

impl CommentAuthor {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Self::User),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }
}

/// The type/severity of a review comment.
///
/// AI-generated comments include a type so the frontend can decide how to
/// display them: `information` comments become hold-A annotations while
/// other types render as normal inline comments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentType {
    /// Informational note — rendered as an annotation overlay.
    Information,
    /// Suggestion for improvement.
    Suggestion,
    /// Warning about a potential issue.
    Warning,
    /// Bug or correctness issue.
    Issue,
}

impl CommentType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Information => "information",
            Self::Suggestion => "suggestion",
            Self::Warning => "warning",
            Self::Issue => "issue",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "information" => Some(Self::Information),
            "suggestion" => Some(Self::Suggestion),
            "warning" => Some(Self::Warning),
            "issue" => Some(Self::Issue),
            _ => None,
        }
    }
}

/// A comment attached to a specific location in a file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: String,
    pub path: String,
    pub span: Span,
    pub content: String,
    pub author: CommentAuthor,
    /// The type/severity of this comment. `None` for user-authored comments.
    pub comment_type: Option<CommentType>,
    pub created_at: i64,
    /// When the comment was soft-deleted. `None` means active.
    pub deleted_at: Option<i64>,
    /// The GitHub API comment ID, set after posting to GitHub.
    pub github_comment_id: Option<i64>,
    /// The type of GitHub comment: "review" (inline) or "issue" (fallback).
    pub github_comment_type: Option<String>,
    /// Whether the local content has been edited since the last GitHub sync.
    pub github_comment_stale: bool,
    /// The note session started from this comment's "Note" button, if any.
    pub note_session_id: Option<String>,
    /// The commit session started from this comment's "Commit" button, if any.
    pub commit_session_id: Option<String>,
}

impl Comment {
    pub fn new(path: impl Into<String>, span: Span, content: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            path: path.into(),
            span,
            content: content.into(),
            author: CommentAuthor::User,
            comment_type: None,
            created_at: now_timestamp(),
            deleted_at: None,
            github_comment_id: None,
            github_comment_type: None,
            github_comment_stale: false,
            note_session_id: None,
            commit_session_id: None,
        }
    }

    pub fn with_author(mut self, author: CommentAuthor) -> Self {
        self.author = author;
        self
    }

    pub fn with_comment_type(mut self, comment_type: CommentType) -> Self {
        self.comment_type = Some(comment_type);
        self
    }

    /// Whether this comment counts as a visible review comment: active and
    /// not `information`. Information comments are hold-to-reveal annotations,
    /// so the detail view, the branch timeline, and the agent-facing branch
    /// history all leave them out of the comment list and count them separately.
    pub(crate) fn is_visible(&self) -> bool {
        self.deleted_at.is_none() && !matches!(self.comment_type, Some(CommentType::Information))
    }
}

// =============================================================================
// Pipelines
// =============================================================================

/// A step in a command pipeline — either a deterministic shell command or an
/// AI handoff. Pipelines run before (and sometimes instead of) an AI session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PipelineStep {
    /// Run a shell command deterministically.
    #[serde(rename_all = "camelCase")]
    Command {
        /// Human-readable label shown in UI (e.g. "Push to remote").
        label: String,
        /// The shell command to execute.
        command: String,
        /// What to do when this command fails.
        on_failure: FailureStrategy,
    },
    /// Hand off to an AI session with context from prior steps.
    #[serde(rename_all = "camelCase")]
    AiHandoff {
        /// Human-readable label (e.g. "Write PR title and body").
        label: String,
        /// Prompt template — can reference `{step_outputs}` to inject
        /// stdout/stderr from prior command steps.
        prompt_template: String,
    },
}

/// What to do when a command step fails.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum FailureStrategy {
    /// Stop the pipeline immediately, mark it as failed.
    /// If `marker` is set, the pipeline only aborts when the output contains
    /// that string (otherwise falls through to AI handoff).
    #[serde(rename_all = "camelCase")]
    Abort { marker: Option<String> },
    /// Hand off to AI to diagnose and fix the failure.
    #[serde(rename_all = "camelCase")]
    HandoffToAi { prompt_template: String },
    /// Skip this step and continue to the next.
    Continue,
}

/// Status of an individual pipeline step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
}

/// Whether a step is a deterministic command or an AI handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepType {
    Command,
    #[serde(alias = "aihandoff", alias = "aiHandoff")]
    AiHandoff,
}

/// Execution status of a single pipeline step.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineStepStatus {
    pub label: String,
    pub step_type: StepType,
    pub status: StepStatus,
    pub output: Option<String>,
    pub error: Option<String>,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
}

/// Persisted alongside the session. Tracks the execution state of each step.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineExecution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<PipelineKind>,
    /// Remote ref the rebase variant should target (without the `origin/` prefix).
    ///
    /// `None` means the pipeline targets the branch's configured base (today's
    /// default). `Some("feature-x")` records that a "Rebase onto Origin" was
    /// requested so the queued path can re-derive the same steps on dequeue
    /// rather than silently downgrading to a base rebase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebase_target: Option<String>,
    /// Whether the push variant force-pushes (`--force-with-lease`).
    ///
    /// Recorded so a queued push re-derives the same command on dequeue, and so
    /// the queue can tell a pending push from a pending force push. Always
    /// `false` for non-push pipelines.
    #[serde(default, skip_serializing_if = "is_false")]
    pub push_force: bool,
    /// Whether the push variant skips git's `pre-push` hook (`--no-verify`).
    ///
    /// Recorded for the same reasons as `push_force`: a queued "Push without
    /// verifying" must still skip the hook once it is drained, and must not
    /// dedupe into a queued push that runs it. Always `false` for non-push
    /// pipelines.
    #[serde(default, skip_serializing_if = "is_false")]
    pub push_no_verify: bool,
    /// Session this queued pipeline may only run after, and only if it
    /// succeeded.
    ///
    /// What it means today, exactly. It is set on two kinds of row:
    ///
    /// - the force push that `rebase_branch(thenForcePush)` queues behind its
    ///   rebase, where it names that rebase, a pipeline session on the same
    ///   branch;
    /// - the rebase that `restack_children` queues on a branch stacked on
    ///   another, where it names the push of that other branch: a session
    ///   of another branch. The force push behind that rebase is a row of
    ///   the first kind.
    ///
    /// `None` for every other row, including plain queued pushes and
    /// rebases.
    ///
    /// The branch drain and "Start now" consult the gate before starting a
    /// row that carries it (see `pipeline_dependency`): the row waits while
    /// the dependency is queued or running, and is cancelled with the reason
    /// recorded in `error_message` if the dependency failed, was cancelled, or
    /// no longer exists. A `completed` status is not enough on its own. When
    /// the dependency is a rebase, the branch's worktree must have HEAD back
    /// on the branch and contain the rebase target, since a conflict handoff
    /// or an aborted rebase ends `completed` too. When it is a push, the
    /// pushed branch must have no commits origin lacks, since a push handed
    /// to the agent ends `completed` whatever the agent did. A completed
    /// dependency of any other kind releases the row on status alone
    /// (nothing creates one yet).
    ///
    /// The field is a generic "depends on session X" edge, while its uses
    /// are rebase→push on one branch and push→rebase across two, and the
    /// gate's meaning turns on the dependency's kind; whether a narrower
    /// shape would be easier to reason about is an open data-model question
    /// for human review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on_session_id: Option<String>,
    pub steps: Vec<PipelineStepStatus>,
    pub current_step: usize,
    /// Set when pipeline completes without needing AI.
    pub completed_without_ai: bool,
}

impl PipelineExecution {
    /// Create a new pipeline execution from a list of step definitions.
    pub fn from_steps(steps: &[PipelineStep]) -> Self {
        let step_statuses = steps
            .iter()
            .map(|step| match step {
                PipelineStep::Command { label, .. } => PipelineStepStatus {
                    label: label.clone(),
                    step_type: StepType::Command,
                    status: StepStatus::Pending,
                    output: None,
                    error: None,
                    started_at: None,
                    completed_at: None,
                },
                PipelineStep::AiHandoff { label, .. } => PipelineStepStatus {
                    label: label.clone(),
                    step_type: StepType::AiHandoff,
                    status: StepStatus::Pending,
                    output: None,
                    error: None,
                    started_at: None,
                    completed_at: None,
                },
            })
            .collect();

        Self {
            kind: None,
            rebase_target: None,
            push_force: false,
            push_no_verify: false,
            depends_on_session_id: None,
            steps: step_statuses,
            current_step: 0,
            completed_without_ai: false,
        }
    }

    pub fn with_kind(mut self, kind: PipelineKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// When the pipeline's own execution last finished a step (ms): the latest
    /// `completed_at` across its steps, `None` while no step has finished.
    ///
    /// This is the pipeline's completion time as the pipeline itself recorded
    /// it, and the only clock the deferred push trusts for "did a push already
    /// do my job": the session row's `updated_at` is also bumped by bulk
    /// writers (`project_transfer`, `branch_move`) long after a session ends,
    /// but nothing rewrites a finished pipeline's steps. For a pipeline that
    /// handed off to the agent it is the handoff time, which is *earlier* than
    /// the agent's finish; callers comparing it against other sessions' end
    /// times therefore err toward "something finished after this push", the
    /// safe direction.
    pub fn finished_at(&self) -> Option<i64> {
        self.steps.iter().filter_map(|step| step.completed_at).max()
    }

    pub fn with_rebase_target(mut self, target: String) -> Self {
        self.rebase_target = Some(target);
        self
    }

    pub fn with_push_force(mut self, force: bool) -> Self {
        self.push_force = force;
        self
    }

    pub fn with_push_no_verify(mut self, no_verify: bool) -> Self {
        self.push_no_verify = no_verify;
        self
    }

    pub fn with_depends_on_session_id(mut self, session_id: Option<String>) -> Self {
        self.depends_on_session_id = session_id;
        self
    }
}

/// `skip_serializing_if` predicate so non-push pipelines persist no push flag.
fn is_false(value: &bool) -> bool {
    !*value
}

/// Durable identity for command pipelines that the branch queue schedules.
///
/// `Rebase` and `Squash` produce a commit and are linked to their branch through
/// a pending-commit artifact. `Push` and `Pull` produce no artifact and are
/// linked through `Session::branch_id` instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PipelineKind {
    Rebase,
    Squash,
    Push,
    Pull,
}

impl PipelineKind {
    /// The kind as it is serialized (`rebase`, `squash`, `push`, `pull`), for
    /// callers that name a pipeline in text. Exhaustive on purpose: a new kind
    /// gets its spelling here, and `pipeline_kind_as_str_matches_its_serialized_form`
    /// keeps it equal to the serde one.
    pub fn as_str(&self) -> &'static str {
        match self {
            PipelineKind::Rebase => "rebase",
            PipelineKind::Squash => "squash",
            PipelineKind::Push => "push",
            PipelineKind::Pull => "pull",
        }
    }
}

#[cfg(test)]
mod pipeline_tests {
    use super::*;

    #[test]
    fn step_type_serializes_ai_handoff_as_snake_case() {
        let serialized = serde_json::to_string(&StepType::AiHandoff).unwrap();
        assert_eq!(serialized, "\"ai_handoff\"");
        assert_eq!(
            serde_json::from_str::<StepType>("\"ai_handoff\"").unwrap(),
            StepType::AiHandoff
        );
        assert_eq!(
            serde_json::from_str::<StepType>("\"aihandoff\"").unwrap(),
            StepType::AiHandoff
        );
    }

    #[test]
    fn pipeline_kind_as_str_matches_its_serialized_form() {
        let kinds = [
            PipelineKind::Rebase,
            PipelineKind::Squash,
            PipelineKind::Push,
            PipelineKind::Pull,
        ];
        for kind in kinds {
            // Exhaustive, so a new kind fails to compile here until it is
            // added to the list above.
            match kind {
                PipelineKind::Rebase
                | PipelineKind::Squash
                | PipelineKind::Push
                | PipelineKind::Pull => {}
            }
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{}\"", kind.as_str())
            );
            assert_eq!(
                serde_json::from_str::<PipelineKind>(&format!("\"{}\"", kind.as_str())).unwrap(),
                kind
            );
        }
    }

    #[test]
    fn pipeline_kind_is_optional_for_legacy_pipeline_json() {
        let execution: PipelineExecution =
            serde_json::from_str(r#"{"steps":[],"currentStep":0,"completedWithoutAi":false}"#)
                .unwrap();

        assert_eq!(execution.kind, None);
    }

    #[test]
    fn pipeline_rebase_target_is_optional_for_legacy_pipeline_json() {
        let execution: PipelineExecution = serde_json::from_str(
            r#"{"kind":"rebase","steps":[],"currentStep":0,"completedWithoutAi":false}"#,
        )
        .unwrap();

        assert_eq!(execution.rebase_target, None);
    }

    #[test]
    fn pipeline_push_force_is_optional_for_legacy_pipeline_json() {
        let execution: PipelineExecution =
            serde_json::from_str(r#"{"steps":[],"currentStep":0,"completedWithoutAi":false}"#)
                .unwrap();

        assert!(!execution.push_force);
    }

    #[test]
    fn pipeline_push_force_round_trips_and_stays_out_of_non_push_json() {
        let execution = PipelineExecution::from_steps(&[])
            .with_kind(PipelineKind::Push)
            .with_push_force(true);
        let json = serde_json::to_string(&execution).unwrap();

        assert!(json.contains("\"kind\":\"push\""));
        assert!(json.contains("\"pushForce\":true"));
        assert!(
            serde_json::from_str::<PipelineExecution>(&json)
                .unwrap()
                .push_force
        );

        let rebase = PipelineExecution::from_steps(&[]).with_kind(PipelineKind::Rebase);
        assert!(!serde_json::to_string(&rebase)
            .unwrap()
            .contains("pushForce"));
    }

    #[test]
    fn pipeline_push_no_verify_round_trips_and_is_optional_for_legacy_json() {
        let legacy: PipelineExecution = serde_json::from_str(
            r#"{"kind":"push","pushForce":true,"steps":[],"currentStep":0,"completedWithoutAi":false}"#,
        )
        .unwrap();
        assert!(!legacy.push_no_verify);
        assert!(!serde_json::to_string(&legacy)
            .unwrap()
            .contains("pushNoVerify"));

        let no_verify = PipelineExecution::from_steps(&[])
            .with_kind(PipelineKind::Push)
            .with_push_no_verify(true);
        let json = serde_json::to_string(&no_verify).unwrap();
        assert!(json.contains("\"pushNoVerify\":true"), "{json}");
        let read_back = serde_json::from_str::<PipelineExecution>(&json).unwrap();
        assert!(read_back.push_no_verify);
        assert!(!read_back.push_force);
    }

    #[test]
    fn pipeline_dependency_round_trips_and_is_optional_for_legacy_json() {
        let legacy: PipelineExecution = serde_json::from_str(
            r#"{"kind":"push","pushForce":true,"steps":[],"currentStep":0,"completedWithoutAi":false}"#,
        )
        .unwrap();
        assert_eq!(legacy.depends_on_session_id, None);
        assert!(!serde_json::to_string(&legacy)
            .unwrap()
            .contains("dependsOnSessionId"));

        let gated = PipelineExecution::from_steps(&[])
            .with_kind(PipelineKind::Push)
            .with_depends_on_session_id(Some("rebase-1".to_string()));
        let json = serde_json::to_string(&gated).unwrap();
        assert!(json.contains("\"dependsOnSessionId\":\"rebase-1\""));
        assert_eq!(
            serde_json::from_str::<PipelineExecution>(&json)
                .unwrap()
                .depends_on_session_id
                .as_deref(),
            Some("rebase-1")
        );
    }

    #[test]
    fn pipeline_rebase_target_round_trips() {
        let execution: PipelineExecution = serde_json::from_str(
            r#"{"kind":"rebase","rebaseTarget":"feature-x","steps":[],"currentStep":0,"completedWithoutAi":false}"#,
        )
        .unwrap();

        assert_eq!(execution.rebase_target.as_deref(), Some("feature-x"));
        let json = serde_json::to_string(&execution).unwrap();
        assert!(json.contains("\"rebaseTarget\":\"feature-x\""));
    }
}

// =============================================================================
// Suggested Repos (Repo Affinities)
// =============================================================================

/// A repo that has historically been used alongside the current project's repos.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuggestedRepo {
    pub github_repo: String,
    pub subpath: Option<String>,
    pub score: i64,
}

// =============================================================================
// Repo Badges
// =============================================================================

/// A persistent short-name + color badge for a repository (optionally scoped by subpath).
///
/// Badges are shared across all projects — the same repo+subpath always gets the
/// same badge regardless of which project references it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoBadge {
    pub github_repo: String,
    pub subpath: String,
    pub short_name: String,
    pub hue: f64,
    pub created_at: i64,
    pub pinned: bool,
    pub pin_sort_order: Option<i32>,
    pub default_branch: Option<String>,
}
